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
//!
//! # 直播清单（`@type="dynamic"`）
//!
//! 直播 MPD 每轮只给出滚动窗口，展开出的分片会不断重复。这里用
//! [`LiveState`] 记住最近出现过的分片键（URL + Range），每轮只把新分片
//! 转进清单，并按累计序号保持 `seq` 单调——否则 session 会把旧片当新片
//! 重下，或把窗口回退误判成源异常。转出的清单不带 `ENDLIST`，session 会
//! 持续轮询，直到源下播或停滞超时。

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vigilrec_media::dash::{parse_mpd, select_best, DashSegment, DashStream};
use vigilrec_media::m3u8::VariantPolicy;
use vigilrec_net::HttpClient;

use crate::hls::short_url;
use vigilrec_media::IngestError;

use crate::session::{FetchedPlaylist, PlaylistSource};

/// 直播分片去重窗口：记住最近出现过的分片键，避免重拉 MPD 后重复派发。
///
/// 只记窗口而不是全量：24h 长录的分片键有几万条，全量集合会一直涨。
const LIVE_SEEN_WINDOW: usize = 8192;

/// 直播清单的增量状态。
#[derive(Default)]
struct LiveState {
    /// 已派发过的分片键（URL + Range）。
    seen: HashSet<String>,
    /// `seen` 的淘汰顺序。
    order: VecDeque<String>,
    /// 下一个可用的 `seq`（跨轮单调）。
    next_seq: u64,
    /// 是否已经派发过首批分片（决定 init 段挂在哪一轮）。
    started: bool,
    /// 当前增量状态归属的 Representation key：换档时必须重挂新轨 init，保留单调 seq。
    stream_key: Option<String>,
}

impl LiveState {
    /// 过滤出本轮新增分片，返回 `(seq 起点, 新分片, 是否首轮非空)`。
    ///
    /// 第三项用于让 init 段只在**首个非空批次**出现：否则每轮的首片都带
    /// init，写线程会把 `ftyp+moov` 重复写进成品。
    fn take_new(&mut self, segments: &[DashSegment]) -> (u64, Vec<DashSegment>, bool) {
        let mut out = Vec::new();
        for seg in segments {
            // 同一 URL 的不同字节范围是不同分片（SegmentList 常见）。
            let key = match &seg.byte_range {
                Some(r) => format!("{}|{r}", seg.url),
                None => seg.url.clone(),
            };
            if !self.seen.insert(key.clone()) {
                continue;
            }
            self.order.push_back(key);
            out.push(seg.clone());
        }
        while self.order.len() > LIVE_SEEN_WINDOW {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        let first = !self.started && !out.is_empty();
        if !out.is_empty() {
            self.started = true;
        }
        let base = self.next_seq;
        self.next_seq = self
            .next_seq
            .saturating_add(u64::try_from(out.len()).unwrap_or(0));
        (base, out, first)
    }
}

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
    /// 直播清单增量状态（静态清单不会用到）。
    live: Mutex<LiveState>,
    /// 已选中的 Representation 与连续缺失次数（见 [`DashPin`]）。
    pin: Mutex<Option<DashPin>>,
}

/// 已钉住的 DASH 表示。
#[derive(Debug, Clone)]
struct DashPin {
    key: String,
    failures: u32,
}

/// 连续多少轮看不到钉住的表示才重新选轨。
const MAX_PIN_FAILURES: u32 = 3;

/// 表示的唯一键：`Representation@id|bandwidth`。
fn dash_stream_key(s: &DashStream) -> String {
    format!("{}|{}", s.representation_id, s.bandwidth)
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
            live: Mutex::new(LiveState::default()),
            pin: Mutex::new(None),
        }
    }

    /// 清单地址。
    pub fn url(&self) -> &str {
        &self.url
    }

    fn pinned_key(&self) -> Option<String> {
        let guard = self
            .pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(|p| p.key.clone())
    }

    fn pin_stream(&self, s: &DashStream) {
        *self
            .pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(DashPin {
            key: dash_stream_key(s),
            failures: 0,
        });
    }

    fn pin_succeeded(&self) {
        let mut guard = self
            .pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(p) = guard.as_mut() {
            p.failures = 0;
        }
    }

    /// 记一次缺失；返回是否已放弃钉住（达到上限）。
    fn pin_failed(&self) -> bool {
        let mut guard = self
            .pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(p) => {
                p.failures = p.failures.saturating_add(1);
                if p.failures >= MAX_PIN_FAILURES {
                    *guard = None;
                    true
                } else {
                    false
                }
            }
            None => true,
        }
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

/// MPD 里没有可用轨道时的统一错误。
fn no_stream_error(streams: &[DashStream]) -> IngestError {
    IngestError::Playlist(format!(
        "MPD 里没有可用的音视频轨（共 {} 条 Representation）",
        streams.len()
    ))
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
        // 档位必须钉住：直播 MPD 每轮重拉，若每轮按策略重选，带宽抖动会让
        // 分辨率和码率在不同 Representation 间来回跳。连续 3 轮看不到才重选。
        let picked = match self.pinned_key() {
            Some(key) => match streams.iter().find(|s| dash_stream_key(s) == key) {
                Some(s) => {
                    self.pin_succeeded();
                    s
                }
                None => {
                    if !self.pin_failed() {
                        return Err(IngestError::Playlist(
                            "钉住的 DASH 表示本轮缺失，等待重试".to_string(),
                        ));
                    }
                    tracing::warn!("钉住的 DASH 表示连续缺失，重新选轨");
                    let s = pick_stream(&streams, self.variant)
                        .ok_or_else(|| no_stream_error(&streams))?;
                    // 重选轨后立即钉住新轨，避免下一轮 pin 仍指旧轨又切回形成 A↔B 抖动。
                    self.pin_stream(s);
                    s
                }
            },
            None => {
                let s =
                    pick_stream(&streams, self.variant).ok_or_else(|| no_stream_error(&streams))?;
                self.pin_stream(s);
                s
            }
        };
        if !picked.is_video() {
            tracing::warn!(
                url = %short_url(&self.url),
                mime = %picked.mime_type,
                "DASH 只选到音频轨：首版单轨录制，成品将没有画面"
            );
        }
        // 静态 MPD：展开出的就是全集，序号从 0 起、清单带 ENDLIST。
        // 直播 MPD：每轮重拉只派发新分片，序号跨轮单调；空轮返回空清单，
        // 由 session 的空闲/停滞判定决定何时收尾。
        let playlist = if picked.dynamic {
            let (base, fresh, first_batch) = {
                let mut state = self
                    .live
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let key = dash_stream_key(picked);
                if state.stream_key.as_deref() != Some(key.as_str()) {
                    // 换了 Representation：旧轨 init 不再适用，必须让本批首片带新轨 init；
                    // seq 仍跨轨单调，避免与 session 的 dedupe/ordered 冲突。
                    // 保留 seen/order 跨轨 URL(+byteRange) 去重，防止把新轨窗口里已录过的
                    // 重叠分片当成新片再下一遍拼在后面造成内容重复。
                    state.started = false;
                    state.stream_key = Some(key);
                }
                state.take_new(&picked.segments)
            };
            let mut stream = picked.clone();
            stream.segments = fresh;
            let mut playlist = stream.to_media_playlist(base);
            if !first_batch {
                // 后续批次不再挂 init：初始化段整条流只有一份。
                for s in &mut playlist.segments {
                    s.init = None;
                }
            }
            playlist
        } else {
            picked.to_media_playlist(0)
        };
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
        /// 按调用顺序返回的脚本响应（优先于 `routes`），模拟直播 MPD 滚动。
        script: Mutex<VecDeque<(u16, Vec<u8>)>>,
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

        fn with_script(mut self, body: &str) -> Self {
            self.script
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back((200, body.as_bytes().to_vec()));
            self
        }
    }

    #[async_trait]
    impl HttpClient for FakeClient {
        async fn get(&self, url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(r) = self
                .script
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
            {
                return Ok(HttpResponse {
                    status: r.0,
                    headers: Vec::new(),
                    body: r.1,
                });
            }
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

    fn live_mpd(publish: &str) -> String {
        format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
    availabilityStartTime="2024-01-01T00:00:00Z" publishTime="{publish}" timeShiftBufferDepth="PT2S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="s-$Number$.m4s" initialization="init.mp4"
                       startNumber="1" timescale="1000" duration="2000"/>
      <Representation id="v" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    }

    #[tokio::test]
    async fn dynamic_mpd_emits_only_new_segments() {
        let first = live_mpd("2024-01-01T00:00:04Z");
        let second = live_mpd("2024-01-01T00:00:06Z");
        let client = Arc::new(FakeClient::new().with_script(&first).with_script(&second));
        let src = HttpDashSource::new(
            client,
            "https://cdn/live.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let a = src.fetch().await.unwrap();
        assert!(!a.playlist.end_list, "直播清单不能带 ENDLIST");
        assert_eq!(a.playlist.segments.len(), 2);
        assert_eq!(a.playlist.segments[0].url, "https://cdn/s-1.m4s");
        assert_eq!(a.playlist.segments[0].seq, 0);
        assert_eq!(a.playlist.segments[1].url, "https://cdn/s-2.m4s");
        assert_eq!(
            a.playlist.segments[0].init.as_deref(),
            Some("https://cdn/init.mp4")
        );

        // 第二轮窗口滑到 2..3：只有 s-3 是新的，seq 必须接着 2 而不是归零。
        let b = src.fetch().await.unwrap();
        assert_eq!(b.playlist.segments.len(), 1);
        assert_eq!(b.playlist.segments[0].url, "https://cdn/s-3.m4s");
        assert_eq!(b.playlist.segments[0].seq, 2);
        assert!(
            b.playlist.segments[0].init.is_none(),
            "init 只在首个非空批次出现，否则成品会重复写 ftyp+moov"
        );
    }

    #[tokio::test]
    async fn dynamic_representation_switch_reemits_init_with_monotonic_seq() {
        let first = live_mpd("2024-01-01T00:00:04Z"); // s-1, s-2
        let second = live_mpd("2024-01-01T00:00:06Z"); // s-2（重叠）, s-3（新）
        let client = Arc::new(FakeClient::new().with_script(&first).with_script(&second));
        let src = HttpDashSource::new(
            client,
            "https://cdn/live.mpd",
            Vec::new(),
            VariantPolicy::HighestBitrate,
        );
        let a = src.fetch().await.unwrap();
        assert_eq!(a.playlist.segments.len(), 2);
        // 模拟钉住的 Representation 重选后切到新轨：保留跨轨 URL 去重，只对真正
        // 未录过的分片重发并挂新轨 init（重叠的 s-2 不能重复拼进成品）。
        src.live.lock().unwrap().stream_key = Some("other-stream|1".to_string());
        let switched = src.fetch().await.unwrap();
        assert_eq!(
            switched.playlist.segments.len(),
            1,
            "重叠分片必须去重不重录"
        );
        assert_eq!(switched.playlist.segments[0].url, "https://cdn/s-3.m4s");
        assert_eq!(
            switched.playlist.segments[0].seq, 2,
            "换轨后 seq 必须接着旧轨单调递增，不能回退重号"
        );
        assert_eq!(
            switched.playlist.segments[0].init.as_deref(),
            Some("https://cdn/init.mp4"),
            "换 Representation 后新分片批次首片必须重挂新 init"
        );
    }
}
