//! 八个渠道实现（`docs/2-分层设计/18-通知与告警分发.md` §4）。
//!
//! 每个渠道一个文件，全部只依赖 `vigilrec_net::HttpClient`（邮件走 lettre），
//! 这样代理分腿、ECH、限流都自动复用 `net.proxies` 配置——自己另起一套出站
//! 会让「Discord 能发、Telegram 发不出」这种问题变成无法排查的黑箱。
//!
//! ## 文案口径
//!
//! 所有渠道共用 [`title`] / [`body`]，只有 Discord 走 embed 卡片（它支持富文本，
//! 纯文本会浪费掉封面与字段对齐）。**文案里绝不出现凭据**：`detail` 在
//! `Event` 构造时已脱敏，渠道层再拼的任何字段都只用 `room`/`kind`/`level`。

pub mod bark;
pub mod discord;
pub mod email;
pub mod generic;
pub mod gotify;
pub mod ntfy;
pub mod telegram;
pub mod wxpusher;

use std::sync::Arc;

use vigilrec_net::HttpClient;

use crate::channel::{Channel, ChannelError, ChannelKind, ChannelSpec, ExtraParams};
use crate::event::{AlertKind, Event};

/// HTTP 客户端句柄。
///
/// `Arc<dyn HttpClient>` 没有 `Debug`，而每个渠道结构体都 derive 了 `Debug`
/// （排障时想看「这条渠道配到哪」）。这里包一层给个占位 `Debug`，
/// 顺带让 `new(spec, client)` 能接受任意 `Arc<具体客户端>`——否则每个渠道
/// 的构造函数都要在调用点写 `as Arc<dyn HttpClient>`，而 `channels::build`
/// 只有一处，测试里却有七处。
#[derive(Clone)]
pub struct Client(Arc<dyn HttpClient>);

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpClient")
    }
}

impl<T: HttpClient + 'static> From<Arc<T>> for Client {
    fn from(value: Arc<T>) -> Self {
        Client(value)
    }
}

impl Client {
    /// 从 trait object 构造（`channels::build` 用）。
    pub fn new(client: Arc<dyn HttpClient>) -> Self {
        Client(client)
    }
}

impl std::ops::Deref for Client {
    type Target = dyn HttpClient;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

/// 事件标题（各渠道的「标题/主题」统一口径）。
///
/// 有房间时是「房间名 · 分类」，全局事件只有分类。刻意不把 `level` 拼进标题：
/// 大多数推送客户端的标题会被截断，级别信息在正文首行更可靠。
pub fn title(ev: &Event) -> String {
    match ev.room.as_deref() {
        Some(room) if !room.is_empty() => format!("{room} · {}", kind_label(ev.kind)),
        _ => kind_label(ev.kind).to_string(),
    }
}

/// 事件正文。
pub fn body(ev: &Event) -> String {
    let mut out = String::with_capacity(ev.detail.len() + 32);
    out.push_str(&format!("[{}] ", ev.level.as_str()));
    out.push_str(&ev.detail);
    if let Some(room) = ev.room.as_deref() {
        if !room.is_empty() {
            out.push_str(&format!("\n房间：{room}"));
        }
    }
    out
}

/// 分类的中文短名（渠道文案用）。
///
/// 与 `i18n_key` 分开：前端查翻译表，外部渠道直接发中文——
/// 用户的手机通知里出现 `notify.disk_low` 毫无意义。
pub fn kind_label(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::RecordStart => "开始录制",
        AlertKind::RecordStop => "录制结束",
        AlertKind::DiskLow => "磁盘空间不足",
        AlertKind::DiskOk => "磁盘空间恢复",
        AlertKind::DiskError => "磁盘探测失败",
        AlertKind::CookieInvalid => "平台鉴权失效",
        AlertKind::DecryptFailed => "解密失败",
        AlertKind::PermanentError => "不可恢复错误",
        AlertKind::RoomBackoff => "进入退避",
        AlertKind::RoomPhase => "阶段切换",
        AlertKind::StreamChanged => "换轨重连",
        AlertKind::ProxyDegraded => "代理质量下降",
        AlertKind::ProxyExitMismatch => "代理出口异常",
        AlertKind::RecordingGapsGrowing => "录制缺口增长",
        AlertKind::FfmpegFallbackSpike => "ffmpeg 兜底激增",
    }
}

/// 按已装配的 [`ChannelSpec`] 造渠道实例。
///
/// 返回 `Box<dyn Channel>` 而不是枚举：渠道数量会继续长（用户会要求飞书/钉钉），
/// 枚举会让每加一个渠道都要改 `Dispatcher` 的 match。
pub fn build(spec: &ChannelSpec, client: &Client) -> Result<Box<dyn Channel>, ChannelError> {
    match spec.kind {
        ChannelKind::Generic => Ok(Box::new(generic::GenericChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        ChannelKind::Telegram => Ok(Box::new(telegram::TelegramChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        ChannelKind::Discord => Ok(Box::new(discord::DiscordChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        ChannelKind::Bark => Ok(Box::new(bark::BarkChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        ChannelKind::Gotify => Ok(Box::new(gotify::GotifyChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        ChannelKind::Ntfy => Ok(Box::new(ntfy::NtfyChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
        // 邮件走 SMTP，不需要 HTTP 客户端。
        ChannelKind::Email => Ok(Box::new(email::EmailChannel::plain(spec.clone())?)),
        ChannelKind::Wxpusher => Ok(Box::new(wxpusher::WxPusherChannel::new(
            spec.clone(),
            client.clone(),
        )?)),
    }
}

/// 取 `extra` 里的单值，缺失时报「配置非法」。
pub(crate) fn require_one(spec: &ChannelSpec, what: &str) -> Result<String, ChannelError> {
    match &spec.extra {
        ExtraParams::One(v) if !v.is_empty() => Ok(v.clone()),
        _ => Err(ChannelError::BadConfig {
            kind: spec.kind.as_str(),
            reason: format!("缺 {what}：{}", spec.kind.extra_hint()),
        }),
    }
}

/// 把 `NetError` 映射成渠道错误。
///
/// 分类决定重试策略：`Timeout`/`Request` 可重试；`Status` 带状态码由
/// `ChannelError::is_retryable` 判；`Decode`/`Proxy`/`RateLimited` 里只有
/// `RateLimited` 可重试。
pub(crate) fn map_net_error(kind: ChannelKind, err: vigilrec_net::NetError) -> ChannelError {
    use vigilrec_net::NetError;
    match err {
        NetError::Status { status, .. } => ChannelError::Status {
            kind: kind.as_str(),
            status,
        },
        NetError::RateLimited(detail) => ChannelError::Network {
            kind: kind.as_str(),
            detail: vigilrec_config::security::redact_text(&detail),
        },
        other => ChannelError::Network {
            kind: kind.as_str(),
            detail: vigilrec_config::security::redact_text(&other.to_string()),
        },
    }
}

/// 校验 2xx（大多数渠道靠状态码判成功）。
///
/// 非 2xx 时**按状态码分成两类**：
///
/// - **可重试**（408/429/5xx）→ [`ChannelError::Status`]，由 `Dispatcher` 重试。
///   这类响应体通常是网关错误页，带上去只是噪音。
/// - **不可重试**（其余 4xx）→ [`ChannelError::Rejected`]，带响应体前 200 字节。
///   渠道侧的业务报错（`chat_id` 写错、token 过期、webhook 被删）全在 body 里，
///   只报状态码等于让人去猜——而这类错误恰恰是用户最需要看到原因的。
pub(crate) fn require_success(
    kind: ChannelKind,
    status: u16,
    body: &[u8],
) -> Result<(), ChannelError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    if matches!(status, 408 | 429 | 500..=599) {
        return Err(ChannelError::Status {
            kind: kind.as_str(),
            status,
        });
    }
    let text = String::from_utf8_lossy(body);
    let snippet: String = text.chars().take(200).collect();
    Err(ChannelError::Rejected {
        kind: kind.as_str(),
        detail: format!("HTTP {status}：{snippet}"),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::event::{Event, Level};

    #[test]
    fn title_includes_room_when_present() {
        let ev = Event::new(AlertKind::DiskLow, "剩余 3GB", 1).with_room("alice");
        assert_eq!(title(&ev), "alice · 磁盘空间不足");
        let global = Event::new(AlertKind::DiskLow, "剩余 3GB", 1);
        assert_eq!(title(&global), "磁盘空间不足");
    }

    #[test]
    fn body_starts_with_level_and_ends_with_room() {
        let ev = Event::new(AlertKind::CookieInvalid, "cookie 已失效", 1)
            .with_room("bob")
            .with_level(Level::Error);
        let b = body(&ev);
        assert!(b.starts_with("[error] cookie 已失效"), "{b}");
        assert!(b.contains("\n房间：bob"), "{b}");
    }

    #[test]
    fn every_kind_has_a_chinese_label() {
        for k in AlertKind::all() {
            let label = kind_label(k);
            assert!(!label.is_empty(), "{k} 缺中文名");
            assert!(!label.is_ascii(), "{k} 的中文名 `{label}` 里没有汉字");
        }
    }

    #[test]
    fn success_range_is_2xx() {
        for s in [200u16, 201, 204, 299] {
            assert!(require_success(ChannelKind::Generic, s, b"").is_ok(), "{s}");
        }
        for s in [301u16, 400, 401, 403, 404] {
            assert!(
                require_success(ChannelKind::Generic, s, b"x").is_err(),
                "{s}"
            );
        }
        // 5xx / 429 / 408 走 Status，可重试。
        for s in [408u16, 429, 500, 503] {
            let e = require_success(ChannelKind::Generic, s, b"x").unwrap_err();
            assert_eq!(e.code(), "notify.status", "{s}");
            assert!(e.is_retryable(), "{s} 应可重试");
        }
    }

    #[test]
    fn rejected_body_is_truncated() {
        let long = "x".repeat(1000);
        let err = require_success(ChannelKind::Telegram, 400, long.as_bytes()).unwrap_err();
        match err {
            ChannelError::Rejected { detail, .. } => {
                assert!(detail.chars().count() <= 220, "截断失效：{}", detail.len());
            }
            other => panic!("期望 Rejected，实得 {other:?}"),
        }
    }
}
