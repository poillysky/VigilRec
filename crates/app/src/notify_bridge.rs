//! 成品通知投递（`18§6` / N-6 + N-7 的装配侧实现）。
//!
//! ## 为什么实现放在 `app` 而不是 `post` 或 `notify`
//!
//! `post` 只定义接缝 [`vigilrec_post::Notifier`]（它不能依赖 `notify`，
//! 否则 `app → post → notify` 与 `app → notify` 并列关系会成环）；
//! `notify` 只提供渠道与协议（它不该知道「成品」这个概念，那是后处理层的词汇）。
//! **只有 `app` 同时看见两边**，所以桥接实现落在这里。
//!
//! ## 三条投递路线
//!
//! | 目标 | 视频大小 | 路线 |
//! |---|---|---|
//! | Discord | 任意 | 只发卡片 + 封面（webhook 附件硬上限 10 MiB，视频必超） |
//! | Telegram | ≤ 内联预算（50 MiB） | Bot API `sendVideo`（multipart） |
//! | Telegram | > 内联预算 | MTProto 直传（[`vigilrec_notify::DirectUploader`]） |
//!
//! 内联预算不是 Telegram 的限制（它 2 GiB 以内都收），是**本项目的内存限制**：
//! `HttpClient::post` 的 body 是 `Vec<u8>`，multipart 编码还要再复制一份，
//! 真按 2 GiB 走内联会让进程 RSS 涨 4 GiB。
//!
//! ## 为什么封面失败不算失败
//!
//! 封面是 ffmpeg 抽帧的副产品，抽不出来（损坏片、纯音频）时文字信息仍有价值。
//! 但**视频上传失败算失败**：那才是用户等的东西。

use std::path::Path;
use std::sync::Arc;

use vigilrec_config::store::ConfigStore;
use vigilrec_notify::channel::ChannelKind;
use vigilrec_notify::channels::telegram::split_token_and_chat;
use vigilrec_notify::mtproto::UploadRoute;
use vigilrec_notify::upload::{mime_for, Attachment, FormBuilder};
use vigilrec_notify::{
    discord_payload_with_attachment, exceeds_limit, human_bytes, make_boundary, Client,
    DirectUploader,
};
use vigilrec_post::notify_nodes::ArtifactNotice;
use vigilrec_post::Notifier;

/// 成品通知投递器。
pub struct ArtifactNotifier {
    store: Arc<ConfigStore>,
    /// 凭据目录（`data/secrets/`）：Telegram 公钥表、MTProto 会话。
    secrets_dir: std::path::PathBuf,
    /// 纯文本/JSON 投递（api 腿）。
    client: Client,
    /// 封面与视频 multipart 上传（upload 腿，避免与大文件下载抢带宽）。
    upload_client: Client,
}

impl std::fmt::Debug for ArtifactNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印 client 与 store 内容：前者含渠道 URL（Discord webhook 的
        // path 就是凭据），后者是整个配置（含 token）。
        f.debug_struct("ArtifactNotifier")
            .field("secrets_dir", &self.secrets_dir)
            .finish_non_exhaustive()
    }
}

impl ArtifactNotifier {
    /// 装配。
    pub fn new(
        store: Arc<ConfigStore>,
        secrets_dir: impl Into<std::path::PathBuf>,
        client: Client,
        upload_client: Client,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            secrets_dir: secrets_dir.into(),
            client,
            upload_client,
        })
    }

    /// 找到某个平台第一条可用渠道的 `(url, extra)`。
    ///
    /// 只取第一条：成品通知是「一场录制一条」，发给多个群等于刷屏，
    /// 而告警（`Dispatcher`）才是需要扇出的场景。
    fn first_channel(&self, kind: ChannelKind) -> Option<(String, String)> {
        let cfg = self.store.load_full();
        cfg.alert
            .channels
            .iter()
            .find(|c| ChannelKind::parse(&c.kind) == Some(kind))
            .map(|c| (c.url.clone(), c.extra.clone()))
    }

    async fn send_discord(&self, notice: &ArtifactNotice) -> Result<(), String> {
        let Some((url, _extra)) = self.first_channel(ChannelKind::Discord) else {
            return Err("没有配置 discord 渠道".to_string());
        };
        let payload = discord_payload(notice);

        // 封面能带上就带（Discord 卡片没有图会显得很空），超限就退成纯文本。
        if let Some(cover) = notice.cover.as_deref().map(Path::new) {
            if cover.exists() {
                match tokio::fs::read(cover).await {
                    Ok(bytes)
                        if !bytes.is_empty()
                            && !exceeds_limit(ChannelKind::Discord, bytes.len() as u64) =>
                    {
                        return self
                            .post_discord_with_cover(&url, payload, cover, bytes)
                            .await;
                    }
                    Ok(_) => {
                        tracing::warn!(
                            path = %cover.display(),
                            limit = %human_bytes(10 * 1024 * 1024),
                            "封面超出 Discord 附件上限，改发纯文本"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(path = %cover.display(), "读封面失败，改发纯文本：{e}");
                    }
                }
            }
        }

        let body = serde_json::to_vec(&payload).map_err(|e| format!("payload 序列化失败：{e}"))?;
        let headers = vec![(
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        )];
        let resp = self
            .client
            .post(&url, &headers, body)
            .await
            .map_err(|e| format!("Discord 投递失败：{e}"))?;
        ok_or_status("discord", resp.status, &resp.body)
    }

    async fn post_discord_with_cover(
        &self,
        url: &str,
        payload: serde_json::Value,
        cover: &Path,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        let file_name = cover
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cover.jpg".to_string());
        // `attachments` 声明必须与 `files[N]` 对应，否则文件上传成功但卡片里不显示。
        let payload = discord_payload_with_attachment(&payload, &file_name);
        let payload_json =
            serde_json::to_string(&payload).map_err(|e| format!("payload 序列化失败：{e}"))?;
        let mut form = FormBuilder::new(&make_boundary(vigilrec_state::disk::now_ms() as i64, 0));
        form.text("payload_json", &payload_json)
            .file(&Attachment::new(
                "files[0]",
                &file_name,
                &mime_for(&file_name),
                bytes,
            ));
        let body = form.finish();
        let headers = vec![("Content-Type".to_string(), form.content_type())];
        let resp = self
            .upload_client
            .post(url, &headers, body)
            .await
            .map_err(|e| format!("Discord 上传失败：{e}"))?;
        ok_or_status("discord", resp.status, &resp.body)
    }

    async fn send_telegram(&self, notice: &ArtifactNotice) -> Result<(), String> {
        let Some((url, extra)) = self.first_channel(ChannelKind::Telegram) else {
            return Err("没有配置 telegram 渠道".to_string());
        };
        let spec = vigilrec_notify::ChannelSpec::build("telegram", &url, &extra)
            .map_err(|e| format!("telegram 渠道配置不合法：{e}"))?;
        let (token, chat_id) =
            split_token_and_chat(&spec).map_err(|e| format!("telegram 渠道配置不合法：{e}"))?;

        let caption = telegram_caption(notice);
        let video = Path::new(&notice.video);
        let cfg = self.store.load_full();

        // 路线与执行层用同一个函数判，避免「这里说内联、那里说直传」。
        match vigilrec_notify::route_for_file(&cfg.mtproto, &self.secrets_dir, notice.size_bytes) {
            Ok(UploadRoute::BotApi) if video.exists() => {
                drop(cfg);
                self.send_video_bot_api(&token, &chat_id, video, &caption)
                    .await
            }
            _ => {
                // 内联预算之外，或会话/凭据缺失——交给直传给出具体原因。
                let uploader = DirectUploader::from_config(&cfg.mtproto, &self.secrets_dir);
                drop(cfg);
                match uploader.upload(video, &caption).await {
                    Ok(out) => {
                        tracing::info!(bytes = out.bytes, parts = out.parts, "Telegram 直传完成");
                        Ok(())
                    }
                    Err(e) => Err(format!("Telegram 直传失败（{}）：{e}", e.code())),
                }
            }
        }
    }

    async fn send_video_bot_api(
        &self,
        token: &str,
        chat_id: &str,
        video: &Path,
        caption: &str,
    ) -> Result<(), String> {
        let bytes = tokio::fs::read(video)
            .await
            .map_err(|e| format!("读视频失败：{e}"))?;
        let file_name = video
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video.mp4".to_string());
        let mut form = FormBuilder::new(&make_boundary(vigilrec_state::disk::now_ms() as i64, 1));
        form.text("chat_id", chat_id)
            .text("caption", caption)
            .text("supports_streaming", "true")
            .file(&Attachment::new(
                "video",
                &file_name,
                &mime_for(&file_name),
                bytes,
            ));
        let body = form.finish();
        let headers = vec![("Content-Type".to_string(), form.content_type())];
        let endpoint = format!("https://api.telegram.org/bot{token}/sendVideo");
        let resp = self
            .upload_client
            .post(&endpoint, &headers, body)
            .await
            // 错误里不能带出 endpoint（含 token）。
            .map_err(|_| "Telegram sendVideo 网络失败".to_string())?;
        ok_or_status("telegram", resp.status, &resp.body)
    }
}

#[async_trait::async_trait]
impl Notifier for ArtifactNotifier {
    async fn notify_artifact(&self, notice: &ArtifactNotice) -> Result<(), String> {
        match notice.target {
            "discord" => self.send_discord(notice).await,
            "telegram" => self.send_telegram(notice).await,
            other => Err(format!("未知通知目标：{other}")),
        }
    }
}

/// 2xx 通过，其余把状态码与前 200 字节带出（`body` 里可能有平台的原因说明）。
fn ok_or_status(kind: &str, status: u16, body: &[u8]) -> Result<(), String> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(body);
    let snippet: String = text.chars().take(200).collect();
    Err(format!("{kind} 返回 HTTP {status}：{snippet}"))
}

/// Discord 卡片文案。
pub fn discord_payload(notice: &ArtifactNotice) -> serde_json::Value {
    serde_json::json!({
        "embeds": [{
            "title": title(notice),
            "description": body_text(notice),
            "color": 0x34_98_DB,
            "footer": { "text": format!("VigilRec · {}", notice.target) },
        }]
    })
}

/// Telegram 说明文字（上限 1024 字符，超出 Telegram 直接 400）。
pub fn telegram_caption(notice: &ArtifactNotice) -> String {
    let mut text = format!("*{}*\n{}", title(notice), body_text(notice));
    if text.chars().count() > 1000 {
        text = text.chars().take(999).collect::<String>() + "…";
    }
    text
}

/// 标题：`{主播} · 录制完成`。
fn title(notice: &ArtifactNotice) -> String {
    let who = if notice.username.is_empty() {
        notice.room_name.clone()
    } else {
        notice.username.clone()
    };
    if who.is_empty() {
        "录制完成".to_string()
    } else {
        format!("{who} · 录制完成")
    }
}

/// 正文：大小 / 时长 / 分辨率 / 文件名。
fn body_text(notice: &ArtifactNotice) -> String {
    let mut parts = vec![format!("大小 {}", human_bytes(notice.size_bytes))];
    if let Some(secs) = notice.duration_secs {
        parts.push(format!("时长 {}", format_duration(secs)));
    }
    if let Some(res) = &notice.resolution {
        parts.push(format!("分辨率 {res}"));
    }
    let name = Path::new(&notice.video)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.is_empty() {
        parts.push(format!("文件 `{name}`"));
    }
    parts.join(" · ")
}

/// `1h02m03s` 形态。
fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(target: &'static str, size: u64, dur: Option<f64>) -> ArtifactNotice {
        ArtifactNotice {
            target,
            video: "/tmp/a/stream_20261205_120000.mp4".to_string(),
            cover: None,
            size_bytes: size,
            duration_secs: dur,
            resolution: Some("1920x1080".to_string()),
            username: "alice".to_string(),
            room_name: "房间一".to_string(),
        }
    }

    #[test]
    fn title_prefers_the_username() {
        assert_eq!(title(&notice("telegram", 1, None)), "alice · 录制完成");
        let mut n = notice("telegram", 1, None);
        n.username.clear();
        assert_eq!(title(&n), "房间一 · 录制完成");
        n.room_name.clear();
        assert_eq!(title(&n), "录制完成");
    }

    #[test]
    fn body_lists_size_duration_resolution_and_name() {
        let text = body_text(&notice("telegram", 1536, Some(3725.0)));
        assert!(text.contains("大小 1.5KB"), "{text}");
        assert!(text.contains("时长 1h02m05s"), "{text}");
        assert!(text.contains("分辨率 1920x1080"), "{text}");
        assert!(text.contains("stream_20261205_120000.mp4"), "{text}");
    }

    #[test]
    fn body_skips_unknown_fields() {
        let mut n = notice("telegram", 0, None);
        n.resolution = None;
        n.video.clear();
        assert_eq!(body_text(&n), "大小 0B");
    }

    #[test]
    fn durations_use_the_shortest_form() {
        assert_eq!(format_duration(9.9), "9s");
        assert_eq!(format_duration(65.0), "1m05s");
        assert_eq!(format_duration(3725.0), "1h02m05s");
        assert_eq!(format_duration(-5.0), "0s");
    }

    #[test]
    fn telegram_caption_is_truncated_to_telegrams_limit() {
        let mut n = notice("telegram", 1, None);
        n.username = "x".repeat(2000);
        let caption = telegram_caption(&n);
        assert!(
            caption.chars().count() <= 1000,
            "{}",
            caption.chars().count()
        );
        assert!(caption.ends_with('…'));
    }

    #[test]
    fn discord_payload_carries_one_embed() {
        let payload = discord_payload(&notice("discord", 1024, Some(5.0)));
        let embeds = payload["embeds"].as_array().expect("embeds");
        assert_eq!(embeds.len(), 1);
        assert_eq!(embeds[0]["title"], "alice · 录制完成");
        assert!(embeds[0]["description"]
            .as_str()
            .expect("desc")
            .contains("1.0KB"));
        assert_eq!(embeds[0]["footer"]["text"], "VigilRec · discord");
    }

    #[test]
    fn ok_or_status_passes_2xx_and_reports_the_rest() {
        assert!(ok_or_status("discord", 204, b"").is_ok());
        let err =
            ok_or_status("discord", 400, "{\"message\":\"bad\"}".as_bytes()).expect_err("必须失败");
        assert!(err.contains("HTTP 400"));
        assert!(err.contains("bad"));
    }

    #[test]
    fn long_error_bodies_are_truncated() {
        let body = "x".repeat(1000);
        let err = ok_or_status("telegram", 500, body.as_bytes()).expect_err("必须失败");
        assert!(err.chars().count() < 260, "{}", err.chars().count());
    }

    #[test]
    fn debug_does_not_leak_the_webhook() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        cfg.alert.channels.push(vigilrec_config::AlertChannel {
            kind: "discord".to_string(),
            url: "https://discord.com/api/webhooks/1/SUPERSECRET".to_string(),
            extra: String::new(),
        });
        let store = Arc::new(ConfigStore::from_config(dir.path().join("config.yml"), cfg));
        let notifier = ArtifactNotifier::new(
            store,
            dir.path(),
            Client::new(Arc::new(DummyClient)),
            Client::new(Arc::new(DummyClient)),
        );
        let text = format!("{notifier:?}");
        assert!(
            !text.contains("SUPERSECRET"),
            "Debug 不能带出 webhook：{text}"
        );
    }

    #[test]
    fn missing_channel_is_reported_not_panicked() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        let store = Arc::new(ConfigStore::from_config(dir.path().join("config.yml"), cfg));
        let notifier = ArtifactNotifier::new(
            store,
            dir.path(),
            Client::new(Arc::new(DummyClient)),
            Client::new(Arc::new(DummyClient)),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(notifier.notify_artifact(&notice("discord", 1, None)))
            .expect_err("必须失败");
        assert!(err.contains("没有配置 discord 渠道"), "{err}");
    }

    #[test]
    fn unknown_target_is_rejected() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut cfg = vigilrec_config::Config::default();
        cfg.normalize();
        let store = Arc::new(ConfigStore::from_config(dir.path().join("config.yml"), cfg));
        let notifier = ArtifactNotifier::new(
            store,
            dir.path(),
            Client::new(Arc::new(DummyClient)),
            Client::new(Arc::new(DummyClient)),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(notifier.notify_artifact(&notice("mastodon", 1, None)))
            .expect_err("必须失败");
        assert!(err.contains("未知通知目标"), "{err}");
    }

    struct DummyClient;

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for DummyClient {
        async fn get(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            unreachable!()
        }
        async fn post(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
            _: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            unreachable!()
        }
        async fn head(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            unreachable!()
        }
        async fn get_stream(
            &self,
            _: &str,
            _: &vigilrec_net::Headers,
            _: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            unreachable!()
        }
    }
}
