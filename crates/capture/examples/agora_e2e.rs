//! 临时 e2e：用 data/secrets/agora_token.json 里的真实凭据录一段，验证「签名 → 收流」整链。
//!
//! 额外做两件事便于定位：
//! 1. 打印 AP 返回的 edge 列表，并对每个 edge 单独试连、打印真实错误；
//! 2. 用 config.yml 的 api 腿代理构造 HTTP 客户端注入 `AgoraJob`。

use std::sync::Arc;
use std::time::Duration;

use vigilrec_agora::UidMode;
use vigilrec_capture::agora_session::{record, select_ap, AgoraJob};
use vigilrec_capture::limiter::CancelFlag;
use vigilrec_net::{ClientProfile, HostLimiter, HttpClient, LimitConfig, NetClient, ProxyLeg};
use vigilrec_sources::{ProxyLeg as PlanLeg, WebRtcPlan};

#[tokio::main]
async fn main() {
    let raw = std::fs::read_to_string("data/secrets/agora_token.json")
        .expect("读 data/secrets/agora_token.json");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("解析缓存");
    let (key, entry) = v["entries"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .max_by_key(|(_, e)| e["expire"].as_i64().unwrap_or(0))
        })
        .expect("缓存里没有条目");
    let c = &entry["cred"];
    let app_id = c["appid"].as_str().unwrap_or_default().to_string();
    let channel = c["channel"].as_str().unwrap_or_default().to_string();
    let token = c["token"].as_str().unwrap_or_default().to_string();
    let uid_raw = c["uid"].as_str().unwrap_or_default().to_string();
    println!("key={key} channel={channel} uid={uid_raw}");

    // 用 config.yml 的 api 腿代理注入 HTTP（AP 选路走它）。
    let cfg = vigilrec_config::load("config.yml").expect("加载 config.yml");
    let proxy_url = cfg.net.proxies.api.clone();
    println!("api proxy = {proxy_url:?}");
    let limiter = HostLimiter::new(LimitConfig::default());
    let proxy = vigilrec_net::proxy::ProxyConfig::new(&proxy_url);
    let http: Arc<dyn HttpClient> = NetClient::build_leg(
        ClientProfile::browser(&cfg.net.browser_profile),
        Some(&proxy),
        None,
        limiter,
        ProxyLeg::Api,
    )
    .expect("构造带代理客户端");

    let uid = UidMode::parse(&uid_raw);
    for round in 0..2 {
        match select_ap(http.as_ref(), &app_id, &channel, &token, &uid, "SID").await {
            Ok((ap, hint)) => {
                println!(
                    "AP#{round} ok uid={} edges={:?} hint={hint:?}",
                    ap.uid, ap.edges
                );
                for (i, url) in ap.edge_urls().iter().enumerate() {
                    let t0 = std::time::Instant::now();
                    let r = tokio::time::timeout(
                        Duration::from_secs(8),
                        tokio_tungstenite::connect_async(url.clone()),
                    )
                    .await;
                    let ms = t0.elapsed().as_millis();
                    match r {
                        Err(_) => println!("edge[{i}] {url} {ms}ms 超时"),
                        Ok(Err(e)) => println!("edge[{i}] {url} {ms}ms 失败: {e}"),
                        Ok(Ok(_)) => println!("edge[{i}] {url} {ms}ms 连通"),
                    }
                }
            }
            Err(e) => println!("AP#{round} 失败: {e}"),
        }
    }

    let plan = WebRtcPlan {
        app_id,
        channel,
        token,
        uid: uid_raw.parse().unwrap_or(0),
        uid_str: uid_raw,
        string_uid: false,
        proxy: PlanLeg::Direct,
    };

    let dir = std::env::temp_dir().join("vigilrec_agora_e2e");
    let _ = std::fs::remove_dir_all(&dir);
    let cancel = CancelFlag::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(25)).await;
        c2.cancel();
    });

    let job = AgoraJob::new(plan, &dir, "e2e")
        .with_segment_limits(20, 0)
        .with_http(http)
        .with_cancel(cancel);
    match record(job).await {
        Ok(r) => {
            println!(
                "OK output={:?} video={}B audio={}B frames={} wall={:.1}s",
                r.output, r.video_bytes, r.audio_bytes, r.frames, r.wall_span_sec
            );
            for p in &r.parts {
                println!("part {:?} {:?}", p, std::fs::metadata(p).map(|m| m.len()));
            }
        }
        Err((code, msg)) => println!("ERR {code}: {msg}"),
    }
}
