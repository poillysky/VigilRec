//! agora 适配器（对齐 06§6.4 + 11§6.5）。
//!
//! Agora 原生 WebRTC 平台的**信令外层**：probe 判活，resolve 产出 `WebRtcPlan`
//! （app_id/channel/token/uid）。真正的 AP 选路 / join_v3 / SDP / RTP→fMP4 收流
//! 在 `crates/agora` 内实现（06 §6.4 明确「平台适配层只产出 WebRtcPlan」）。
//!
//! 移植参考：refs/girlcams/app/internal/agora/*（ap.go/join.go/record.go）。
//! 这里只做「凭据 → WebRtcPlan」的组装，不做网络收流。

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{LiveStatus, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, WebRtcPlan};

/// agora 适配器。
pub struct Agora;

/// 解析 `agora://{channel}?app_id=..&token=..&uid=..&string_uid=1`。
pub fn parse_agora_url(url: &str) -> Result<WebRtcPlan, SourceError> {
    let rest = url.trim().strip_prefix("agora://").unwrap_or("");
    if rest.is_empty() {
        return Err(SourceError::Unsupported(
            "agora URL 需 agora://channel?...".into(),
        ));
    }
    let (channel, query) = match rest.split_once('?') {
        Some((c, q)) => (c.to_string(), q.to_string()),
        None => (rest.to_string(), String::new()),
    };
    let mut app_id = String::new();
    let mut token = String::new();
    let mut uid: u64 = 0;
    let mut uid_str = String::new();
    let mut string_uid = false;
    for kv in query.split('&') {
        let mut it = kv.splitn(2, '=');
        let k = it.next().unwrap_or("");
        let v = it.next().unwrap_or("");
        match k {
            "app_id" => app_id = urldecode(v),
            "token" => token = urldecode(v),
            "uid" => {
                uid_str = urldecode(v);
                uid = uid_str.parse().unwrap_or(0);
            }
            "string_uid" => string_uid = v == "1" || v.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    // uid 本身不是数字时必须走字符串身份（UUID 等），与 Go 的自动判别一致。
    if !uid_str.trim().is_empty() && uid_str.trim().parse::<u64>().is_err() {
        string_uid = true;
    }
    Ok(WebRtcPlan {
        app_id,
        channel,
        token,
        uid,
        uid_str,
        string_uid,
        // agora 信令（AP 选路/join/ticket 续期）直连：实测直连 AP 四域名可达，
        // 走 api 腿代理反而受代理出口抖动连累（曾导致「AP 选路失败：4 个候选
        // 域名均不可用」）。媒体面本来就是 UDP 直连，不受此影响。
        proxy: ProxyLeg::Direct,
    })
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

#[async_trait]
impl SourceAdapter for Agora {
    fn name(&self) -> &'static str {
        "agora"
    }
    fn matches(&self, url: &str) -> bool {
        url.trim().starts_with("agora://")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        // 凭据格式校验即视为「可尝试在播」；真实 on-air 由 crates/agora join_v3 判定。
        let mut plan = parse_agora_url(room.url)?;
        // URL 里没写 `app_id` 时回落到平台配置：能力矩阵声明了 `app_id` 字段，
        // 用户填了却没生效等于白填。URL 优先——一条链接自带完整凭据时不该被
        // 全局配置覆盖（同一个 App 下可以有多个项目）。
        if plan.app_id.is_empty() {
            if let Some(id) = ctx
                .platform_cfg()
                .and_then(|c| c.extra.get("app_id"))
                .filter(|s| !s.trim().is_empty())
            {
                plan.app_id = id.trim().to_string();
            }
        }
        if plan.channel.is_empty() || plan.token.is_empty() || plan.app_id.is_empty() {
            return Err(SourceError::Auth("agora 缺少 channel/token/app_id".into()));
        }
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: None,
            flags: crate::types::ProbeFlags::NONE,
            title: "agora".into(),
            streamer: plan.channel.clone(),
            cover: None,
            // 保存原始 url + 补全后的 app_id，供 resolve 重建完整 WebRtcPlan
            // （trait 的 resolve 拿不到 RoomRef，也拿不到 AdapterCtx 的配置）。
            opaque: Some(ProbeData(serde_json::json!({
                "url": room.url,
                "channel": plan.channel,
                "app_id": plan.app_id,
            }))),
        })
    }

    async fn resolve(&self, _ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        let url = probe
            .opaque
            .as_ref()
            .and_then(|d| d.0.get("url").and_then(|v| v.as_str()))
            .ok_or_else(|| SourceError::Unsupported("agora 缺少原始 url".into()))?;
        let mut plan = parse_agora_url(url)?;
        if let Some(id) = probe
            .opaque
            .as_ref()
            .and_then(|d| d.0.get("app_id").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
        {
            plan.app_id = id.to_string();
        }
        Ok(StreamPlan::WebRtc(plan))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn probe_then_resolve_roundtrip() {
        use crate::types::{ProxyLeg, StreamPlan};
        // 直接构造 Probe（probe 需要 AdapterCtx，此处只验 resolve 分支）
        let url = "agora://chan9?app_id=A1&token=T1&uid=7";
        let probe = Probe {
            status: LiveStatus::Public,
            raw_status: None,
            flags: crate::types::ProbeFlags::NONE,
            title: "agora".into(),
            streamer: "chan9".into(),
            cover: None,
            opaque: Some(ProbeData(
                serde_json::json!({"url": url, "channel": "chan9"}),
            )),
        };
        let plan = parse_agora_url(url).unwrap();
        assert_eq!(plan.channel, "chan9");
        assert_eq!(plan.app_id, "A1");
        assert_eq!(plan.uid, 7);
        assert_eq!(plan.proxy, ProxyLeg::Direct);
        // opaque 里的 url 能被重新解析成同一 plan
        let again = parse_agora_url(
            probe
                .opaque
                .as_ref()
                .unwrap()
                .0
                .get("url")
                .unwrap()
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(again.channel, plan.channel);
        assert_eq!(again.token, plan.token);
        let _ = StreamPlan::WebRtc(plan);
    }

    use super::*;

    #[test]
    fn non_numeric_uid_forces_string_identity() {
        // Swag 的 uid 是 UUID：原文必须保留并自动切到字符串身份，
        // 否则 AP 收到 uid=0 且 detail["6"] 缺失，只回空 cert/edges。
        let p = parse_agora_url("agora://chan?app_id=APP&token=TOK&uid=6b10804d4d9329b1a5979766")
            .unwrap();
        assert_eq!(p.uid, 0);
        assert_eq!(p.uid_str, "6b10804d4d9329b1a5979766");
        assert!(p.string_uid);
    }

    #[test]
    fn parse_basic() {
        let p =
            parse_agora_url("agora://chan123?app_id=APP&token=TOK&uid=42&string_uid=1").unwrap();
        assert_eq!(p.channel, "chan123");
        assert_eq!(p.app_id, "APP");
        assert_eq!(p.token, "TOK");
        assert_eq!(p.uid, 42);
        assert!(p.string_uid);
    }

    #[test]
    fn parse_no_query() {
        let p = parse_agora_url("agora://onlychan").unwrap();
        assert_eq!(p.channel, "onlychan");
        assert_eq!(p.uid, 0);
        assert!(!p.string_uid);
    }

    #[test]
    fn matches_scheme() {
        let a = Agora;
        assert!(a.matches("agora://x"));
        assert!(!a.matches("https://x"));
    }

    /// 平台配置里的 `app_id` 必须真的被用上。
    ///
    /// 能力矩阵给 agora 声明了 `app_id` 字段，用户填了却只从 URL 取，等于
    /// 白填——这是「矩阵声明」与「适配器读取」脱节的老坑。
    #[tokio::test]
    async fn probe_uses_platform_app_id_when_url_lacks_it() {
        let mut raw = vigilrec_config::Config::default();
        raw.platforms_cfg.insert(
            "agora".into(),
            vigilrec_config::PlatformConfig {
                extra: [("app_id".to_string(), "CFG_APP".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let (http, _) = crate::adapter::tests::fake_client();
        let ctx = AdapterCtx::bare(http, std::sync::Arc::new(raw), "agora");
        let room = RoomRef {
            url: "agora://chan1?token=T1",
            platform: "agora",
            name: "",
        };
        let probe = Agora.probe(&ctx, &room).await.unwrap();
        assert_eq!(
            probe
                .opaque
                .as_ref()
                .unwrap()
                .0
                .get("app_id")
                .unwrap()
                .as_str()
                .unwrap(),
            "CFG_APP"
        );
    }

    /// URL 自带 app_id 时优先用 URL 的，不被全局配置覆盖。
    #[tokio::test]
    async fn probe_prefers_url_app_id_over_platform_config() {
        let mut raw = vigilrec_config::Config::default();
        raw.platforms_cfg.insert(
            "agora".into(),
            vigilrec_config::PlatformConfig {
                extra: [("app_id".to_string(), "CFG_APP".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let (http, _) = crate::adapter::tests::fake_client();
        let ctx = AdapterCtx::bare(http, std::sync::Arc::new(raw), "agora");
        let room = RoomRef {
            url: "agora://chan1?app_id=URL_APP&token=T1",
            platform: "agora",
            name: "",
        };
        let probe = Agora.probe(&ctx, &room).await.unwrap();
        assert_eq!(
            probe
                .opaque
                .as_ref()
                .unwrap()
                .0
                .get("app_id")
                .unwrap()
                .as_str()
                .unwrap(),
            "URL_APP"
        );
    }

    #[test]
    fn urldecode_pct() {
        assert_eq!(urldecode("a%20b+c"), "a b c");
    }
}
