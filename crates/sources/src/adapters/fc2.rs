//! FC2 Live 适配器（`live.fc2.com`，含 `/adult/`）。
//!
//! 主参考：refs/fc2-live-dl-go/fc2/api/{api_client.go,api_websocket.go,api_objects.go}、
//! refs/fc2-live-dl/fc2_live_dl/{fc2.py,FC2LiveDL.py}（第三方标准实现，girlcams 不作参考）。
//!
//! 取流链路（无浏览器，纯 HTTP + WebSocket）：
//! 1. `POST /api/memberApi.php`（form `channel=1&profile=1&user=1&streamid={id}`）
//!    → `data.channel_data`（channelid/version/is_publish/title/image）+
//!    `data.profile_data.name`（主播名）。503 = 限流。
//! 2. `POST /api/getControlServer.php`（form 见 [`CONTROL_FORM`]）→ `{url, control_token}`。
//! 3. 连 `{url}?control_token=...`，发
//!    `{"name":"get_hls_information","arguments":{},"id":1}`，收 `_response_` 的
//!    `playlists / playlists_high_latency / playlists_middle_latency`，按 mode 取最高档。
//! 4. mode：10=150Kbps / 20=400Kbps / 30=1.2Mbps / 40=2Mbps / 50=3Mbps（+0..2 延迟档），
//!    9x=sound；排序键 `mode>=90 ? mode-90 : mode` 降序，取第一条（对齐 Go `SortPlaylists`）。
//!
//! 成人页（`/adult/{id}`）与普通页共用同一套接口；`memberApi` 的 `channel_data.adult`
//! 仅作元信息，不影响取流路径。

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{
    HlsPlan, LiveStatus, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, VariantPolicy,
};

/// FC2 适配器。
pub struct Fc2;

/// 站点根（写进 referer/origin；接口域名固定，不随配置漂移）。
const HOST: &str = "https://live.fc2.com";
const MEMBER_API: &str = "https://live.fc2.com/api/memberApi.php";
const CONTROL_API: &str = "https://live.fc2.com/api/getControlServer.php";

/// 对齐 fc2-live-dl-go `api_client.go`：`2.2.1` 与 `[1]` 之间是**两个空格**。
const CLIENT_VERSION: &str = "2.2.1  [1]";

/// 从发起到拿到清单的总预算（参考实现 5s×5 次重试；这里一次连接即够）。
const WS_TIMEOUT: Duration = Duration::from_secs(15);

/// 心跳/响应等待上限（单条消息）。
const WS_MSG_TIMEOUT: Duration = Duration::from_secs(10);

/// 从 URL（或裸频道号）提取 FC2 channel id。
///
/// 支持 `https://live.fc2.com/{id}/`、`https://live.fc2.com/adult/{id}/` 与纯数字。
fn channel_id(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() {
        return None;
    }
    if u.chars().all(|c| c.is_ascii_digit()) {
        return Some(u.to_string());
    }
    let rest = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !host.eq_ignore_ascii_case("live.fc2.com") {
        return None;
    }
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let id = match segs.as_slice() {
        ["adult", id, ..] => *id,
        [id, ..] => *id,
        _ => return None,
    };
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        Some(id.to_string())
    } else {
        None
    }
}

/// x-www-form-urlencoded 编码（空格按 `+`，对齐 Go `url.Values.Encode`）。
fn form_encode(params: &[(&str, &str)]) -> Vec<u8> {
    let mut out = String::new();
    for (i, (k, v)) in params.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        url_encode_into(&mut out, k);
        out.push('=');
        url_encode_into(&mut out, v);
    }
    out.into_bytes()
}

fn url_encode_into(out: &mut String, s: &str) {
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

/// 请求头：referer/origin + 可选登录 Cookie（FC2 成人内容需登录态）。
fn fc2_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let mut h = vec![
        ("referer".into(), format!("{HOST}/")),
        ("origin".into(), HOST.into()),
        (
            "accept".into(),
            "application/json, text/javascript, */*; q=0.01".into(),
        ),
    ];
    if let Some(cookie) = ctx
        .platform_cfg()
        .map(|c| c.cookie.trim())
        .filter(|s| !s.is_empty())
    {
        h.push(("cookie".into(), cookie.to_string()));
    }
    h
}

/// 从 Cookie 串里取 `l_ortkn`（getControlServer 的 `orz` 参数；无则空串）。
fn orz_from_cookie(ctx: &AdapterCtx) -> String {
    let Some(cookie) = ctx.platform_cfg().map(|c| c.cookie.as_str()) else {
        return String::new();
    };
    cookie
        .split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| k.trim() == "l_ortkn")
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default()
}

/// HTML 实体反转义（FC2 标题形如 `A &amp; B`）。
fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" | "#39" => out.push('\''),
            "nbsp" => out.push(' '),
            _ => {
                if let Some(num) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .filter(|n| *n <= 0x10FFFF)
                    .and_then(char::from_u32)
                {
                    out.push(num);
                } else if let Some(num) = entity
                    .strip_prefix('#')
                    .and_then(|d| d.parse::<u32>().ok())
                    .filter(|n| *n <= 0x10FFFF)
                    .and_then(char::from_u32)
                {
                    out.push(num);
                } else {
                    out.push_str(&tail[..=end]);
                }
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// JSON 数字宽容解析：FC2 部分字段有时是 `1`、有时是 `"1"`。
fn loose_i64(v: &serde_json::Value) -> i64 {
    match v {
        serde_json::Value::Number(n) => n.as_i64().unwrap_or(0),
        serde_json::Value::String(s) => s.trim().parse().unwrap_or(0),
        serde_json::Value::Bool(b) => i64::from(*b),
        _ => 0,
    }
}

#[derive(Deserialize)]
struct MemberApiResponse {
    #[serde(default)]
    data: Option<MemberData>,
}

#[derive(Deserialize)]
struct MemberData {
    #[serde(default)]
    channel_data: Option<ChannelData>,
    #[serde(default)]
    profile_data: Option<ProfileData>,
}

#[derive(Deserialize, Default)]
struct ChannelData {
    #[serde(default)]
    channelid: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    is_publish: serde_json::Value,
    #[serde(default)]
    adult: serde_json::Value,
}

#[derive(Deserialize, Default)]
struct ProfileData {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct ControlResponse {
    #[serde(default)]
    url: String,
    #[serde(default)]
    control_token: String,
}

#[derive(Deserialize, Default)]
struct HlsInfo {
    #[serde(default)]
    playlists: Vec<Playlist>,
    #[serde(default)]
    playlists_high_latency: Vec<Playlist>,
    #[serde(default)]
    playlists_middle_latency: Vec<Playlist>,
}

#[derive(Deserialize, Default, Clone)]
struct Playlist {
    #[serde(default)]
    mode: i64,
    #[serde(default)]
    url: String,
}

/// 排序键：sound 档（9x）平移到 0..=2，避免压过最低画质档（10）。
fn mode_key(mode: i64) -> i64 {
    if mode >= 90 {
        mode - 90
    } else {
        mode
    }
}

/// 三组清单合并、按 mode 降序，取最高可用档的 URL。
fn pick_best(info: &HlsInfo) -> Option<String> {
    let mut all: Vec<&Playlist> = info
        .playlists
        .iter()
        .chain(info.playlists_high_latency.iter())
        .chain(info.playlists_middle_latency.iter())
        .collect();
    all.sort_by_key(|p| std::cmp::Reverse(mode_key(p.mode)));
    all.into_iter()
        .map(|p| p.url.trim())
        .find(|u| !u.is_empty())
        .map(str::to_string)
}

/// 会员接口探测（probe 与 resolve 共用）。
async fn fetch_channel(
    ctx: &AdapterCtx,
    id: &str,
) -> Result<(ChannelData, Option<ProfileData>), SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = fc2_headers(ctx);
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = form_encode(&[
        ("channel", "1"),
        ("profile", "1"),
        ("user", "1"),
        ("streamid", id),
    ]);
    let resp = http.post(MEMBER_API, &headers, body).await?;
    if resp.status == 503 {
        return Err(SourceError::RateLimited {
            message: "fc2 memberApi 503".into(),
            retry_after: Some(Duration::from_secs(180)),
        });
    }
    if !resp.is_success() {
        return Err(SourceError::Upstream(format!(
            "fc2 memberApi HTTP {}",
            resp.status
        )));
    }
    let parsed: MemberApiResponse = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("fc2 memberApi 解析失败: {e}")))?;
    let data = parsed
        .data
        .ok_or_else(|| SourceError::Upstream("fc2 memberApi 缺少 data".into()))?;
    let channel = data
        .channel_data
        .ok_or_else(|| SourceError::Upstream("fc2 memberApi 缺少 channel_data".into()))?;
    Ok((channel, data.profile_data))
}

#[async_trait]
impl SourceAdapter for Fc2 {
    fn name(&self) -> &'static str {
        "fc2"
    }

    fn matches(&self, url: &str) -> bool {
        channel_id(url).is_some()
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let id = channel_id(room.url)
            .ok_or_else(|| SourceError::Unsupported(format!("无法解析 FC2 频道: {}", room.url)))?;
        let (channel, profile) = fetch_channel(ctx, &id).await?;

        let live = loose_i64(&channel.is_publish) > 0;
        let streamer = profile
            .as_ref()
            .and_then(|p| p.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let title = html_unescape(&channel.title);
        let cover = {
            let image = channel.image.trim();
            if image.is_empty() {
                None
            } else if image.starts_with("http://") || image.starts_with("https://") {
                Some(image.to_string())
            } else {
                Some(format!("{HOST}{image}"))
            }
        };

        if !live {
            return Ok(Probe {
                live: false,
                status: LiveStatus::Offline,
                title,
                streamer,
                cover,
                opaque: None,
            });
        }

        let opaque = ProbeData(serde_json::json!({
            "channel_id": if channel.channelid.is_empty() { id } else { channel.channelid.clone() },
            "version": channel.version,
            "title": title,
            "is_adult": loose_i64(&channel.adult) > 0,
        }));
        Ok(Probe {
            live: true,
            status: LiveStatus::Public,
            title,
            streamer,
            cover,
            opaque: Some(opaque),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live {
            return Err(SourceError::Offline);
        }
        let opaque = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("fc2 probe 缺少 opaque 上下文".into()))?;
        let channel_id = opaque
            .0
            .get("channel_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SourceError::Upstream("fc2 probe 缺少 channel_id".into()))?;
        let version = opaque
            .0
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let mut headers = fc2_headers(ctx);
        headers.push((
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        let orz = orz_from_cookie(ctx);
        let body = form_encode(&[
            ("channel_id", channel_id),
            ("mode", "play"),
            ("orz", &orz),
            ("channel_version", version),
            ("client_version", CLIENT_VERSION),
            ("client_type", "pc"),
            ("client_app", "browser_hls"),
            ("ipv6", ""),
        ]);
        let resp = http.post(CONTROL_API, &headers, body).await?;
        if !resp.is_success() {
            return Err(SourceError::Upstream(format!(
                "fc2 getControlServer HTTP {}",
                resp.status
            )));
        }
        let ctrl: ControlResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("fc2 getControlServer 解析失败: {e}")))?;
        if ctrl.url.trim().is_empty() {
            return Err(SourceError::Upstream(
                "fc2 getControlServer 未返回 WS 地址".into(),
            ));
        }

        // WS 握手沿用同一组头（Cookie 决定成人内容的登录身份）。
        let sep = if ctrl.url.contains('?') { '&' } else { '?' };
        let mut token = String::new();
        url_encode_into(&mut token, &ctrl.control_token);
        let ws_url = format!("{}{sep}control_token={token}", ctrl.url.trim());

        let mut ws = http.websocket(&ws_url, &headers).await?;
        let result = async {
            ws.send_text(r#"{"name":"get_hls_information","arguments":{},"id":1}"#)
                .await?;
            let deadline = tokio::time::Instant::now() + WS_TIMEOUT;
            loop {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() {
                    return Err(SourceError::Upstream("fc2 WS 等待清单超时".into()));
                }
                let wait = left.min(WS_MSG_TIMEOUT);
                let msg = tokio::time::timeout(wait, ws.recv_text())
                    .await
                    .map_err(|_| SourceError::Upstream("fc2 WS 收消息超时".into()))?;
                let Some(msg) = msg else {
                    return Err(SourceError::Upstream("fc2 WS 提前关闭".into()));
                };
                let text = msg?;
                let value: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|e| SourceError::Upstream(format!("fc2 WS 消息不是 JSON: {e}")))?;
                match value.get("name").and_then(|v| v.as_str()).unwrap_or("") {
                    "_response_" => {
                        let args = value.get("arguments").cloned().unwrap_or_default();
                        let info: HlsInfo = serde_json::from_value(args).map_err(|e| {
                            SourceError::Upstream(format!("fc2 WS 清单结构异常: {e}"))
                        })?;
                        return pick_best(&info)
                            .ok_or_else(|| SourceError::Upstream("fc2 WS 未返回可用清单".into()));
                    }
                    "control_disconnection" => {
                        let code = value
                            .get("arguments")
                            .and_then(|a| a.get("code"))
                            .map(loose_i64)
                            .unwrap_or(0);
                        return Err(match code {
                            4101 => SourceError::Auth("fc2 付费节目，需购票/登录".into()),
                            4507 => SourceError::Auth("fc2 需要登录（Cookie 失效）".into()),
                            4512 => SourceError::Upstream("fc2 多连接限制".into()),
                            _ => SourceError::Upstream(format!("fc2 WS 断开 code={code}")),
                        });
                    }
                    "publish_stop" => return Err(SourceError::Offline),
                    _ => continue,
                }
            }
        }
        .await;
        ws.close().await;
        let url = result?;

        Ok(StreamPlan::Hls(HlsPlan {
            url,
            alternates: Vec::new(),
            headers: vec![
                ("referer".into(), format!("{HOST}/")),
                ("origin".into(), HOST.into()),
            ],
            // 清单/分片与控制接口同属 FC2 域，沿用 api 腿出口（日本代理通常只需一条）。
            proxy: ProxyLeg::Api,
            mouflon: None,
            // FC2 每个 mode 直接给媒体清单，不需要再选变体。
            variant: VariantPolicy::First,
            key_decoder: None,
        }))
    }
}

// ===== 在线房间列表（对齐 fc2-live-dl-go `FindUnrestrictedStream` 的接口） =====

/// 列表分区：成人（`/adult/contents/allchannellist.php`）与全站普通区。
pub const FC2_ROOM_TABS: &[&str] = &["adult", "all"];

/// 单页上限（上游一次返回全量，本地分页）。
pub const FC2_ROOM_LIMIT_MAX: u32 = 120;

const ADULT_LIST_API: &str = "https://live.fc2.com/adult/contents/allchannellist.php";
const ALL_LIST_API: &str = "https://live.fc2.com/contents/allchannellist.php";

#[derive(Debug, Deserialize)]
struct ChannelListResponse {
    #[serde(default)]
    is_adult: serde_json::Value,
    #[serde(default)]
    channel: Vec<ListChannel>,
}

#[derive(Debug, Deserialize, Default)]
struct ListChannel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    start: String,
    #[serde(default)]
    sex: String,
    #[serde(default)]
    lang: String,
    #[serde(default)]
    count: serde_json::Value,
    #[serde(default)]
    login: serde_json::Value,
    #[serde(default)]
    pay: serde_json::Value,
}

/// 在线房间条目（前端渲染用）。
#[derive(Debug, Clone, Serialize)]
pub struct Fc2Room {
    /// FC2 channel id（建房间用）。
    pub id: String,
    /// 主播名。
    pub name: String,
    pub title: String,
    /// 可直接建房间的直播间地址（成人区带 `/adult/`）。
    pub url: String,
    pub cover: String,
    pub online: bool,
    /// 当前观看人数（官方卡片「人气」圈内数字）。
    pub viewers: u64,
    pub start: String,
    /// 付费节目（开播后 WS 会回 4101）。
    pub paid: bool,
    /// 需要登录态（`login>0`）。
    pub login_required: bool,
    pub adult: bool,
    pub gender: String,
    pub language: String,
}

impl Fc2 {
    /// 拉一页在线房间。
    ///
    /// `tab` 必须是 [`FC2_ROOM_TABS`] 之一；上游一次给全量，本地按 `offset/limit`
    /// 切片。`limit=0` 表示取 [`FC2_ROOM_LIMIT_MAX`]。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<Fc2Room>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        let (api, adult) = match tab.as_str() {
            "adult" => (ADULT_LIST_API, true),
            "all" => (ALL_LIST_API, false),
            _ => {
                return Err(SourceError::Unsupported(format!(
                    "未知 FC2 分区: {tab}（可用: adult/all）"
                )))
            }
        };
        let limit = if limit == 0 {
            FC2_ROOM_LIMIT_MAX
        } else {
            limit.min(FC2_ROOM_LIMIT_MAX)
        };
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let resp = http.get(api, &fc2_headers(ctx)).await?;
        if !resp.is_success() {
            return Err(match resp.status {
                429 | 503 => SourceError::RateLimited {
                    message: format!("fc2 列表 HTTP {}", resp.status),
                    retry_after: Some(Duration::from_secs(60)),
                },
                status => SourceError::Upstream(format!("fc2 列表 HTTP {status}")),
            });
        }
        let parsed: ChannelListResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("fc2 列表解析失败: {e}")))?;
        let adult = adult || loose_i64(&parsed.is_adult) > 0;
        let mut rooms: Vec<Fc2Room> = parsed
            .channel
            .into_iter()
            .filter(|c| !c.id.trim().is_empty())
            .map(|c| {
                let path = if adult {
                    format!("/adult/{}/", c.id)
                } else {
                    format!("/{}/", c.id)
                };
                Fc2Room {
                    url: format!("{HOST}{path}"),
                    title: html_unescape(&c.title),
                    name: html_unescape(&c.name),
                    cover: c.image.trim().to_string(),
                    online: true,
                    viewers: loose_i64(&c.count).max(0) as u64,
                    start: c.start,
                    paid: loose_i64(&c.pay) > 0,
                    login_required: loose_i64(&c.login) > 0,
                    adult,
                    gender: c.sex,
                    language: c.lang,
                    id: c.id,
                }
            })
            .collect();
        // 上游按开播顺序返回，挂机房（`count=1`）全挤在前面。官方列表按人气
        // 排序，这里同样按观看人数降序（同人数再按开播时间新的在前）。
        rooms.sort_by(|a, b| {
            b.viewers
                .cmp(&a.viewers)
                .then_with(|| b.start.cmp(&a.start))
        });
        let total = rooms.len() as u64;
        let start = (offset as usize).min(rooms.len());
        let end = (start + limit as usize).min(rooms.len());
        rooms = rooms.split_off(start);
        rooms.truncate(end - start);
        Ok((rooms, total))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_channel_id_forms() {
        assert_eq!(channel_id("12345678").as_deref(), Some("12345678"));
        assert_eq!(
            channel_id("https://live.fc2.com/12345678/").as_deref(),
            Some("12345678")
        );
        assert_eq!(
            channel_id("https://live.fc2.com/12345678/?from=list").as_deref(),
            Some("12345678")
        );
        assert_eq!(
            channel_id("https://live.fc2.com/adult/12345678/").as_deref(),
            Some("12345678")
        );
        assert!(channel_id("https://live.fc2.com/adult/").is_none());
        assert!(channel_id("https://stripchat.com/12345").is_none());
        assert!(channel_id("https://live.fc2.com/abc/").is_none());
    }

    #[test]
    fn picks_highest_mode_preferring_video() {
        let info = HlsInfo {
            playlists: vec![
                Playlist {
                    mode: 30,
                    url: "a".into(),
                },
                Playlist {
                    mode: 50,
                    url: "b".into(),
                },
            ],
            playlists_high_latency: vec![Playlist {
                mode: 42,
                url: "c".into(),
            }],
            playlists_middle_latency: vec![Playlist {
                mode: 92,
                url: "sound".into(),
            }],
        };
        assert_eq!(pick_best(&info).as_deref(), Some("b"));
    }

    #[test]
    fn sound_only_falls_back_to_sound() {
        let info = HlsInfo {
            playlists: vec![],
            playlists_high_latency: vec![],
            playlists_middle_latency: vec![
                Playlist {
                    mode: 91,
                    url: "hq-sound".into(),
                },
                Playlist {
                    mode: 92,
                    url: "mid-sound".into(),
                },
            ],
        };
        assert_eq!(pick_best(&info).as_deref(), Some("mid-sound"));
    }

    #[test]
    fn form_encodes_like_go() {
        let body = form_encode(&[("client_version", CLIENT_VERSION), ("ipv6", "")]);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "client_version=2.2.1++%5B1%5D&ipv6="
        );
    }

    #[test]
    fn unescapes_title_entities() {
        assert_eq!(html_unescape("A &amp; B"), "A & B");
        assert_eq!(html_unescape("&lt;x&gt; &#39;q&#39;"), "<x> 'q'");
        assert_eq!(html_unescape("100% &unknown;"), "100% &unknown;");
    }
}
