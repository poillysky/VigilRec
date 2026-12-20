//! generic 兜底适配器：只做协议/容器识别与透传（对齐 06§6.5）。
//!
//! 只接受显式 `platform: generic` 的直链房间（m3u8/flv/mp4/ts）。
//! 不抓页面、不猜签名。移植自 refs/girlcams/app/internal/live/generic.go。

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{
    Container, DashPlan, DirectPlan, FlvPlan, HlsKeys, HlsPlan, LiveStatus, Probe, ProxyLeg,
    RoomRef, RtmpPlan, StreamPlan, VariantPolicy,
};

/// 通用直链适配器。
pub struct Generic;

/// 判断 URL 是否为直属流地址（按路径后缀 / rtmp·rtsp 协议；不对整串 contains 以免误判域名）。
pub fn is_direct_stream_url(url: &str) -> bool {
    let low = url.trim().to_lowercase();
    if low.starts_with("rtmp://") || low.starts_with("rtsp://") {
        return true;
    }
    // 去掉 query / fragment 后只看路径后缀
    let path = low
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .split("://")
        .nth(1)
        .unwrap_or(&low);
    let path = path.split('/').next_back().unwrap_or(path);
    [".m3u8", ".mpd", ".flv", ".mp4", ".ts"]
        .iter()
        .any(|p| path.ends_with(p))
}

#[async_trait]
impl SourceAdapter for Generic {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn matches(&self, url: &str) -> bool {
        is_direct_stream_url(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        if room.url.is_empty() {
            return Err(SourceError::Unsupported("空地址".into()));
        }
        if !is_direct_stream_url(room.url) {
            return Err(SourceError::Unsupported(format!(
                "非直链流地址: {}",
                room.url
            )));
        }
        // 可播校验（对齐 girlscam generic::probe）：直链虽无法判「在播」，但至少确认
        // 服务端返回的是真流而非错误页/鉴权页——
        //   HLS(m3u8) 拉一小段文本，必须形如 `#EXTM3U`（去 BOM/前导空白）；
        //   FLV/MP4/TS 用 HEAD 看状态码（2xx 即可，不需要 body）。
        let cdn = ctx.http_for(vigilrec_config::ProfileLeg::Cdn);
        let lower = room.url.to_ascii_lowercase();
        // RTMP/RTSP 是协议（不是 HTTP 路径），HEAD/GET 无法用于可播校验——直接放行，
        // 由录制器用 ffmpeg/ffprobe 判定连接与在播。
        if lower.starts_with("rtmp://") || lower.starts_with("rtsp://") {
            return Ok(Probe {
                status: LiveStatus::Public,
                raw_status: Some(if lower.starts_with("rtmp://") {
                    "rtmp".into()
                } else {
                    "rtsp".into()
                }),
                flags: crate::types::ProbeFlags::NONE,
                title: "stream".into(),
                streamer: "stream".into(),
                cover: None,
                opaque: Some(crate::types::ProbeData(
                    serde_json::json!({ "url": room.url }),
                )),
            });
        }
        let path = room
            .url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let http_status: u16;
        if path.ends_with(".m3u8") {
            let resp = cdn
                .get(room.url, &Vec::new())
                .await
                .map_err(SourceError::from)?;
            if !resp.is_success() {
                // 401/403/429 是平台明确拒绝，不是「链接不通」：带状态返回，
                // 面板显示需登录/受限/限流并按状态退避（docs/04 §4 generic 行）。
                // 404/410 对直链只意味着「此刻没有这条流」（未开播/换 CDN），
                // 不是「房间不存在」——落 `unknown` 保留上次状态继续重试，
                // 绝不判 `not_found` 摘队（§5 规则 3）。
                if matches!(resp.status, 404 | 410) {
                    return Ok(Probe::offline("stream", LiveStatus::Unknown));
                }
                if let Some(status) = LiveStatus::from_http_status(resp.status) {
                    return Ok(Probe::offline("stream", status));
                }
                tracing::debug!(status = resp.status, "generic HLS 非明确状态，落 unknown");
                return Ok(Probe::offline("stream", LiveStatus::Unknown));
            }
            http_status = resp.status;
            let text = String::from_utf8_lossy(&resp.body);
            if !text
                .trim_start_matches('\u{feff}')
                .trim_start()
                .starts_with("#EXTM3U")
            {
                tracing::debug!("generic 响应不是合法 m3u8，落 unknown");
                return Ok(Probe::offline("stream", LiveStatus::Unknown));
            }
        } else {
            let status = cdn
                .head(room.url, &Vec::new())
                .await
                .map_err(SourceError::from)?;
            if !(200..300).contains(&status) {
                if matches!(status, 404 | 410) {
                    return Ok(Probe::offline("stream", LiveStatus::Unknown));
                }
                if let Some(state) = LiveStatus::from_http_status(status) {
                    return Ok(Probe::offline("stream", state));
                }
                tracing::debug!(status, "generic 直链非明确状态，落 unknown");
                return Ok(Probe::offline("stream", LiveStatus::Unknown));
            }
            http_status = status;
        }
        // 直链流无法探测「是否在播」，交给录制器用 ffprobe 判定；这里已确认可播，按可录处理。
        // 关键：把原始 url 存进 opaque，供 resolve 复用（trait 的 resolve 拿不到 RoomRef）。
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some(format!("http={http_status}")),
            flags: crate::types::ProbeFlags::NONE,
            title: "stream".into(),
            streamer: "stream".into(),
            cover: None,
            opaque: Some(crate::types::ProbeData(
                serde_json::json!({ "url": room.url }),
            )),
        })
    }

    async fn resolve(&self, _ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        let url = probe
            .opaque
            .as_ref()
            .and_then(|d| d.0.get("url").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
            .ok_or_else(|| SourceError::Unsupported("generic 缺少直链地址".into()))?;
        Ok(plan_for_url(url))
    }
}

/// 按后缀把直链映射为对应 StreamPlan（.m3u8→Hls，.mpd→Dash，.flv→Flv，.mp4/.ts→Direct）。
pub fn plan_for_url(url: String) -> StreamPlan {
    let low = url
        .to_lowercase()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_string();
    if low.starts_with("rtmp://") {
        StreamPlan::Rtmp(RtmpPlan {
            url,
            headers: vec![],
            proxy: ProxyLeg::Direct,
        })
    } else if low.ends_with(".m3u8") {
        StreamPlan::Hls(HlsPlan {
            single_connection: false,
            url,
            alternates: Vec::new(),
            headers: vec![],
            proxy: ProxyLeg::Direct,
            keys: HlsKeys::PLAIN,
            variant: VariantPolicy::HighestBitrate,
        })
    } else if low.ends_with(".mpd") {
        StreamPlan::Dash(DashPlan {
            url,
            headers: vec![],
            proxy: ProxyLeg::Direct,
            variant: VariantPolicy::HighestBitrate,
        })
    } else if low.ends_with(".flv") {
        StreamPlan::Flv(FlvPlan {
            url,
            headers: vec![],
            proxy: ProxyLeg::Direct,
        })
    } else {
        let container = if low.ends_with(".ts") {
            Container::Ts
        } else {
            Container::Mp4
        };
        StreamPlan::Direct(DirectPlan {
            url,
            headers: vec![],
            proxy: ProxyLeg::Direct,
            container,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 可编程 mock：body/status 按用例设定，供 probe 的可播校验使用。
    struct MockHttp {
        status: u16,
        body: &'static [u8],
    }

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for MockHttp {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Ok(vigilrec_net::HttpResponse {
                status: self.status,
                body: self.body.to_vec(),
                headers: vec![],
            })
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Ok(self.status)
        }
        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    fn ctx_with(http: MockHttp) -> AdapterCtx {
        AdapterCtx::bare(
            std::sync::Arc::new(http),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "generic",
        )
    }

    /// 合法 m3u8 + 200，模拟正常可播的直链。
    fn ctx() -> AdapterCtx {
        ctx_with(MockHttp {
            status: 200,
            body: b"#EXTM3U\n#EXT-X-VERSION:3\n",
        })
    }

    #[test]
    fn matches_stream_exts() {
        let g = Generic;
        assert!(g.matches("https://x/a.m3u8"));
        assert!(g.matches("https://x/a.flv?t=1"));
        assert!(g.matches("rtmp://x/live/1"));
        assert!(!g.matches("https://stripchat.com/foo"));
    }

    #[tokio::test]
    async fn probe_live_by_ext() {
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.m3u8",
            name: "r",
        };
        let p = g.probe(&ctx(), &room).await.unwrap();
        assert!(p.live());
    }

    #[test]
    fn plan_dispatch_by_suffix() {
        assert_eq!(plan_for_url("https://x/a.m3u8".into()).protocol(), "hls");
        assert_eq!(plan_for_url("https://x/a.mpd".into()).protocol(), "dash");
        // 查询串要剥掉再判后缀：CDN 常把签名挂在 `?` 后面。
        assert_eq!(
            plan_for_url("https://x/a.mpd?sig=1".into()).protocol(),
            "dash"
        );
        assert_eq!(plan_for_url("https://x/a.flv".into()).protocol(), "flv");
        assert_eq!(plan_for_url("https://x/a.mp4".into()).protocol(), "direct");
        // RTMP 按协议前缀判定（不能按后缀，rtmp://host/app/stream 无扩展名）。
        assert_eq!(plan_for_url("rtmp://x/live/1".into()).protocol(), "rtmp");
    }

    #[test]
    fn no_false_positive_on_domain() {
        // 域名里含 .mp4 但路径不是流 → 不匹配
        assert!(!is_direct_stream_url("https://x.mp4cdn.com/page"));
        assert!(is_direct_stream_url("https://x.com/live/a.m3u8?token=1"));
        assert!(is_direct_stream_url("http://h/path/seg.ts#frag"));
    }

    #[tokio::test]
    async fn probe_then_resolve_roundtrip() {
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.m3u8",
            name: "r",
        };
        let p = g.probe(&ctx(), &room).await.unwrap();
        assert!(p.opaque.is_some());
        let plan = g.resolve(&ctx(), &p).await.unwrap();
        assert_eq!(plan.protocol(), "hls");
    }

    #[tokio::test]
    async fn resolve_from_opaque_url() {
        let g = Generic;
        let mut probe = Probe::offline("r", LiveStatus::Public);
        probe.opaque = Some(crate::types::ProbeData(
            serde_json::json!({"url":"https://x/a.flv"}),
        ));
        let plan = g.resolve(&ctx(), &probe).await.unwrap();
        assert_eq!(plan.protocol(), "flv");
    }

    #[tokio::test]
    async fn probe_rejects_non_playlist_body() {
        // HLS 直链返回的是错误页/鉴权页而非 m3u8 → 无法判定，落 unknown 保留上次状态。
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.m3u8",
            name: "r",
        };
        let ctx = ctx_with(MockHttp {
            status: 200,
            body: b"<html>403 forbidden</html>",
        });
        let p = g.probe(&ctx, &room).await.unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[tokio::test]
    async fn probe_hls_404_is_unknown() {
        // HLS 直链 404 只说明此刻没有这条流（未开播/换 CDN），落 `unknown` 继续轮询。
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.m3u8",
            name: "r",
        };
        let gone = ctx_with(MockHttp {
            status: 404,
            body: b"",
        });
        let p = g.probe(&gone, &room).await.unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[tokio::test]
    async fn probe_accepts_bom_prefixed_playlist() {
        // 带 UTF-8 BOM 的 m3u8 也应判合法。
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.m3u8",
            name: "r",
        };
        let ctx = ctx_with(MockHttp {
            status: 200,
            body: b"\xef\xbb\xbf#EXTM3U\n",
        });
        assert!(g.probe(&ctx, &room).await.unwrap().live());
    }

    #[tokio::test]
    async fn probe_flv_head_status_gate() {
        // FLV 直链 HEAD 非 2xx → 404/410 与 5xx 都落 `unknown`（保留上次状态，
        // 不挂红字、不计平台熔断）。
        let g = Generic;
        let room = RoomRef {
            platform: "generic",
            url: "https://x/a.flv",
            name: "r",
        };
        let gone = ctx_with(MockHttp {
            status: 404,
            body: b"",
        });
        let p = g.probe(&gone, &room).await.unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
        let broken = ctx_with(MockHttp {
            status: 500,
            body: b"",
        });
        let p = g.probe(&broken, &room).await.unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(g.probe(&broken, &room).await.is_ok());
        let ok = ctx_with(MockHttp {
            status: 200,
            body: b"",
        });
        assert!(g.probe(&ok, &room).await.unwrap().live());
    }
}
