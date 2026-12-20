//! bigo 适配器（对齐 06-L1适配器扩展规范）。
//!
//! 主参考：
//! - `refs/bigo-live-recorder/internal/bigo/client.go`（`Check` 表单、headers、needLogin）
//! - `refs/bigo-live-recorder/internal/bigo/hls.go`（保护头还原，本 crate 只产 Plan）
//! - `refs/streamget/streamget/platforms/bigo/live_stream.py`（最简 API 流程）
//! - `refs/DouyinLiveRecorder-main/src/spider.py:824-877`（同源实现）
//!
//! 取流链路：
//! 1. 房间号：`https://www.bigo.tv/<id>`、链接里的 `&h=<id>`、纯 `id`；
//! 2. `POST https://ta.bigo.tv/official_website/studio/getInternalStudioInfo`
//!    表单 `siteId=<id>&verify=&token=&isEncrypt=0&supportHevc=0`；
//! 3. `code=0` 且 `data.alive=1` 为在播，播放地址优先 `hls_src`，其次 `cdn_src`；
//! 4. `needLogin=true` 的房间必须带 `uniqid` Cookie，否则明确报凭据错误。
//!
//! 带 `#EXT-X-BIGO-WEB-PROTECTION` 的分片由 `vigilrec_media::m3u8` 解析、
//! `capture` 侧还原，适配器不参与字节处理。

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::list_cache::ListCache;
use crate::error::SourceError;
use crate::types::{
    GuestKind, HlsKeys, HlsPlan, LiveStatus, NativeGuestPlan, NativePlan, Probe, ProbeData,
    ProxyLeg, RoomRef, StreamPlan, VariantPolicy,
};
use vigilrec_bigo::{
    BigoError, Hub, PJoinChannelRes, ProxyDialer, RoomKind, Session as LinkdSession, SessionSource,
};

/// 出厂入口域名（`platforms_cfg.bigo.extra.host` 可覆盖，供健康检查展示）。
pub const HOST_DEFAULT: &str = "https://www.bigo.tv";

/// 房间信息 API 基址。
const API_BASE: &str = "https://ta.bigo.tv/official_website";

/// 浏览器 UA（对齐 bigo-live-recorder macOS 分支）。
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36";

/// 默认 `Accept-Language`（配置未填时）。
const DEFAULT_LANG: &str = "en-US,en;q=0.9";

/// 参考实现 `setRequestHeaders` 的 Client Hints / Fetch Metadata。
/// BIGO 的边缘会按这些头区分浏览器与脚本，缺失时可能直接 403。
const SEC_CH_UA: &str = r#""Google Chrome";v="155", "Chromium";v="155", "Not(A:Brand";v="24""#;
const SEC_CH_UA_PLATFORM: &str = r#""macOS""#;

// ---------------------------------------------------------------------------
// 原生取流（Linkd Hub + pJoinChannel）
// ---------------------------------------------------------------------------

/// 进程级网页设备号（平台配置未显式指定时使用）。参考实现默认 `web_<rand>`。
static BIGO_DEVICE_ID: LazyLock<String> = LazyLock::new(|| {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("web_{hex}")
});

/// `platforms_cfg.bigo.extra.device_id` 优先，否则用进程级随机值。
fn device_id_from_cfg(pc: Option<&vigilrec_config::PlatformConfig>) -> String {
    pc.and_then(|c| c.extra.get("device_id"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| BIGO_DEVICE_ID.clone())
}

/// `platforms_cfg.bigo.extra.native=false` 时启用「网页优先」：
/// 有网页 HLS/FLV 地址就录网页（短连接分片，抗抖动），没有地址再回退原生。
///
/// 多嘉宾房例外：网页混流不可信，仍强制原生。不配置时保持原行为
/// （优先原生原画，失败再回退网页）。
fn web_first_enabled(pc: Option<&vigilrec_config::PlatformConfig>) -> bool {
    pc.and_then(|c| c.extra.get("native"))
        .map(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("false")
                || v == "0"
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("no")
        })
        .unwrap_or(false)
}

#[derive(Debug, Default, Deserialize)]
struct MessagingResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<MessagingData>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MessagingData {
    #[serde(default, rename = "realUser")]
    real_user: Option<RealUser>,
    #[serde(default, rename = "wssLinkd")]
    wss_linkd: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RealUser {
    #[serde(default, rename = "userId", deserialize_with = "de_id_string")]
    user_id: String,
    #[serde(default, rename = "userName")]
    user_name: String,
    #[serde(default, rename = "uidToken")]
    uid_token: String,
    #[serde(default, rename = "deviceId")]
    device_id: String,
}

/// 通过网页 Cookie 换取 Linkd 一次性票据的 `SessionSource`。
///
/// 对齐参考 `Client.Messaging`：只接受 `realUser`（真实账号）票据；游客身份
/// 不能当作监听账号。设备号每次建连前由 Hub 传入。
struct BigoMessaging {
    http: Arc<dyn vigilrec_net::HttpClient>,
    cfg: Arc<vigilrec_config::Config>,
}

fn messaging_headers(pc: Option<&vigilrec_config::PlatformConfig>) -> Vec<(String, String)> {
    let mut h = browser_headers(pc, "application/json, text/plain, */*");
    h.push(("referer".into(), format!("{}/", page_origin(pc))));
    h.push((
        "content-type".into(),
        "application/x-www-form-urlencoded;charset=UTF-8".into(),
    ));
    h
}

fn decode_uid_token(token: &str) -> Option<Vec<u8>> {
    let token = token.trim().trim_end_matches("###VER2");
    if token.is_empty() {
        return None;
    }
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    STANDARD
        .decode(token)
        .or_else(|_| STANDARD_NO_PAD.decode(token))
        .ok()
        .filter(|v| !v.is_empty() && v.len() <= 65535)
}

#[async_trait]
impl SessionSource for BigoMessaging {
    async fn session(&self, device_id: &str) -> Result<LinkdSession, BigoError> {
        let pc = self.cfg.platforms_cfg.get("bigo");
        // 没有 Cookie 就不可能有真实账号票据；不要反复打 API。
        let _cookie = pc
            .and_then(|c| cookie_header(&c.cookie))
            .ok_or(BigoError::InvalidSession)?;
        if device_id.trim().is_empty() {
            return Err(BigoError::InvalidSession);
        }
        let url = format!("{API_BASE}/studio/getWebSocketLink");
        let form = format!("deviceId={}", urlencode(device_id));
        wait_turn().await;
        let resp = self
            .http
            .post(&url, &messaging_headers(pc), form.into_bytes())
            .await
            .map_err(|e| BigoError::Io(format!("BIGO 票据请求失败：{e}")))?;
        if resp.status == 429 {
            let delay = retry_after(&resp);
            penalize(delay).await;
            return Err(BigoError::Io("BIGO 票据请求被限流".into()));
        }
        if !resp.is_success() {
            return Err(BigoError::Io(format!(
                "BIGO 票据接口返回 HTTP {}",
                resp.status
            )));
        }
        let parsed: MessagingResp = serde_json::from_slice(&resp.body)
            .map_err(|e| BigoError::Io(format!("BIGO 票据响应解析失败：{e}")))?;
        let data = parsed.data.ok_or(BigoError::InvalidSession)?;
        let user = data.real_user.ok_or(BigoError::InvalidSession)?;
        if parsed.code != 0 || user.user_name.trim().is_empty() || user.device_id.trim().is_empty()
        {
            return Err(BigoError::InvalidSession);
        }
        let uid = user
            .user_id
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v != 0)
            .ok_or(BigoError::InvalidSession)?;
        let cookie = decode_uid_token(&user.uid_token).ok_or(BigoError::InvalidSession)?;
        Ok(LinkdSession {
            uid,
            username: user.user_name,
            cookie,
            device_id: user.device_id,
            linkd_addresses: vigilrec_bigo::linkd::linkd_addresses(&data.wss_linkd),
        })
    }
}

/// 一个进程内唯一的 BIGO Linkd Hub（同一账号不能并行登录）。
struct BigoNativeRuntime {
    fingerprint: String,
    hub: Arc<Hub>,
    /// 票据接口明确拒绝过当前 Cookie：暂停原生尝试，直到配置指纹变化。
    auth_failed: bool,
}

static BIGO_NATIVE: LazyLock<tokio::sync::Mutex<Option<BigoNativeRuntime>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));

/// 配置指纹：Cookie / 设备号 / 语言 / 域名任一变化都要重建 Hub。
fn native_fingerprint(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    let cookie = cookie_header(&pc.cookie)?;
    Some(format!(
        "{cookie}\u{0}{}\u{0}{}\u{0}{}",
        device_id_from_cfg(Some(pc)),
        pc.language.trim(),
        page_origin(Some(pc))
    ))
}

/// 取（或按需创建）常驻 Hub。返回 `None` 表示当前配置不具备原生条件。
async fn native_hub(ctx: &AdapterCtx) -> Option<Arc<Hub>> {
    let fingerprint = native_fingerprint(ctx)?;
    let mut guard = BIGO_NATIVE.lock().await;
    if let Some(runtime) = guard.as_ref() {
        if runtime.fingerprint == fingerprint {
            return if runtime.auth_failed {
                None
            } else {
                Some(runtime.hub.clone())
            };
        }
    }
    let old = guard.take();
    if let Some(old) = old {
        old.hub.close().await;
    }
    let pc = ctx.platform_cfg();
    let device = device_id_from_cfg(pc);
    let source = Arc::new(BigoMessaging {
        http: ctx.http_for(vigilrec_config::ProfileLeg::Api),
        cfg: ctx.cfg.clone(),
    });
    // Linkd 拨号走 api 腿代理：BIGO Linkd 服务器对源 IP 做地域限制，直连必然被
    // 拒（prepare-login 业务码 10）。与 HTTP 探测同走 api 腿出口才能保证「同一
    // 出口 IP」，避免票据与隧道来源不一致被风控。
    let linkd_proxy = ctx.proxy_for(vigilrec_config::ProfileLeg::Api);
    if !linkd_proxy.is_empty() {
        tracing::info!(
            site_id = %ctx.platform,
            proxy = %vigilrec_net::proxy::mask_proxy(&linkd_proxy),
            "BIGO Linkd 拨号走 api 腿代理"
        );
    } else {
        tracing::warn!("BIGO Linkd 拨号无代理出口，直连可能因源 IP 被 BIGO 拒绝");
    }
    let hub = Arc::new(Hub::new(
        source,
        Arc::new(ProxyDialer::new(linkd_proxy)),
        device,
    ));
    *guard = Some(BigoNativeRuntime {
        fingerprint,
        hub: hub.clone(),
        auth_failed: false,
    });
    Some(hub)
}

/// 票据接口判定 Cookie 无效：停用当前 Hub，避免后台无限重试撞限流。
async fn mark_native_auth_failed(fingerprint: &str) {
    let mut guard = BIGO_NATIVE.lock().await;
    if let Some(runtime) = guard.as_mut() {
        if runtime.fingerprint == fingerprint {
            runtime.auth_failed = true;
            runtime.hub.set_enabled(false);
        }
    }
}

/// pJoin 响应能否支撑原生订阅。
fn native_ready(channel: &PJoinChannelRes) -> bool {
    let ticket_ok = !channel.cookie.is_empty() && channel.cookie.len() <= 65535;
    if !ticket_ok || channel.media.is_empty() {
        return false;
    }
    // 普通房与视频多嘉宾都至少需要一路 video 代理（单流会话按视频路由建流）。
    // 语音多嘉宾没有视频，走 [`guest_ready`] 的分轨路径。
    !channel.video.is_empty()
}

/// pJoin 响应能否支撑多嘉宾分轨订阅。
///
/// 对齐参考 `OriginStream`（`refs/bigo-live-recorder/internal/bigo/native.go:54-63`）：
/// 多嘉宾房只要求票据 `cookie` 非空（≤64KB）且 `media` 非空，**视频代理列表允许为空**
/// ——语音多嘉宾本来就没有视频，混合多嘉宾也可能一个摄像头都没开。
fn guest_ready(channel: &PJoinChannelRes) -> bool {
    !channel.cookie.is_empty() && channel.cookie.len() <= 65535 && !channel.media.is_empty()
}

/// BIGO API 请求串行门。
///
/// 参考 `client.go` 的 `wait()`：所有 API 请求共享一个节流点，默认 2 秒一次；
/// 429 的 `Retry-After` 会变成全局冷却，避免多个房间并发探测把限流越撞越深。
struct BigoGate {
    next: Instant,
    cooldown_until: Option<Instant>,
}

const BIGO_REQUEST_SPACING: Duration = if cfg!(test) {
    Duration::from_millis(1)
} else {
    Duration::from_secs(2)
};

static BIGO_GATE: LazyLock<tokio::sync::Mutex<BigoGate>> = LazyLock::new(|| {
    tokio::sync::Mutex::new(BigoGate {
        next: vigilrec_config::clock::mono(),
        cooldown_until: None,
    })
});

async fn wait_turn() {
    loop {
        let wait = {
            let mut gate = BIGO_GATE.lock().await;
            let now = vigilrec_config::clock::mono();
            let until = gate.cooldown_until.unwrap_or(now).max(gate.next);
            if until <= now {
                gate.next = now + BIGO_REQUEST_SPACING;
                return;
            }
            until - now
        };
        tokio::time::sleep(wait).await;
    }
}

async fn penalize(delay: Duration) {
    // 测试里不要把全局门锁 30 秒；真实 Retry-After 仍原样返回给调度层。
    let delay = if cfg!(test) {
        Duration::from_millis(1)
    } else {
        delay
    };
    let mut gate = BIGO_GATE.lock().await;
    let until = vigilrec_config::clock::mono() + delay;
    gate.cooldown_until = Some(gate.cooldown_until.map_or(until, |old| old.max(until)));
    gate.next = gate.next.max(until);
}

/// 限流冷却下限（对齐参考实现 `max(Retry-After, 30s)`）。
const MIN_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);

/// 解析 `Retry-After`（仅数字秒；HTTP 日期格式保守回落 30 秒），并套上 30 秒下限。
///
/// 参考实现 `Client.request` 对 429/403 取 `max(delay, 30s)`
/// （`refs/bigo-live-recorder/internal/bigo/client.go:341-347`）：平台给出的等待
/// 时长常常短于真实限制窗口，立刻重试只会一直踩在限流里。共享件见
/// [`vigilrec_net::retry_after`]（C9）。
fn retry_after(resp: &vigilrec_net::HttpResponse) -> Duration {
    vigilrec_net::retry_after(resp, MIN_RATE_LIMIT_COOLDOWN).max(MIN_RATE_LIMIT_COOLDOWN)
}

/// 429/403 统一收敛成限流错误，并把全局请求门冷却到 `Retry-After`。
///
/// BIGO 边缘（Cloudflare/Akamai 挑战页）用 403 表达风控与限流，参考实现把两者
/// 放进同一条冷却分支（`client.go:341-349`）。账号被禁这类真实鉴权问题由
/// `Presence` 的 401 分支负责，不会被这条分支掩盖。
async fn rate_limited(resp: &vigilrec_net::HttpResponse, what: &str) -> SourceError {
    let delay = retry_after(resp);
    penalize(delay).await;
    SourceError::RateLimited {
        message: format!("BIGO {what}限流（HTTP {}）", resp.status),
        retry_after: Some(delay),
    }
}

/// bigo 适配器。
pub struct Bigo;

// ---------------------------------------------------------------------------
// URL / 房间号
// ---------------------------------------------------------------------------

/// 取 URL 的 host（忽略 scheme、userinfo、端口）；共享件见
/// [`vigilrec_net::urlx::host_of`]（C5）。
use vigilrec_net::urlx::host_of;

/// 是否为 bigo.tv（含子域）链接。
fn is_bigo_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "bigo.tv" || lower == "www.bigo.tv" || lower.ends_with(".bigo.tv")
}

/// 房间号合法性（对齐参考实现 `ValidID`）。
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != "."
        && id != ".."
        && !id.contains([' ', '/', ':', '?', '#', '%', '\\', '\r', '\n', '\t', '@'])
}

fn validate_id(id: &str) -> Result<String, SourceError> {
    if valid_id(id) {
        Ok(id.to_string())
    } else {
        Err(SourceError::Unsupported(format!(
            "无法解析 bigo 房间号: {id}"
        )))
    }
}

/// 从 URL / 纯 ID 解析 `siteId`。
///
/// 对齐 streamget 的三种输入：`bigo.tv` 页面里的 `&h=<id>`、`bigo.tv/<id>`、
/// 纯 `id`。非 bigo 页面的短链不做猜测（需要抓 HTML 才能可靠解析）。
fn parse_site_id(raw: &str) -> Result<String, SourceError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(SourceError::Unsupported("bigo 房间号为空".into()));
    }

    // `...&h=<id>`（streamget 的 `&h=` 分支）。
    if let Some(rest) = s.split_once("&h=").map(|(_, r)| r) {
        let id = rest.split(['&', '?', '#']).next().unwrap_or("").trim();
        return validate_id(id);
    }

    if s.contains("://") {
        if !host_of(s).is_some_and(is_bigo_host) {
            return Err(SourceError::Unsupported(format!("不是 bigo 链接: {raw}")));
        }
        let after_scheme = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
        let path = after_scheme
            .find('/')
            .map(|i| &after_scheme[i..])
            .unwrap_or("");
        let path = path.split(['?', '#']).next().unwrap_or("");
        let id = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        return validate_id(id);
    }

    // 省略 scheme 的 `www.bigo.tv/<id>`。
    if s.contains("bigo.tv") && s.contains('/') {
        let before_query = s.split(['?', '#']).next().unwrap_or(s);
        let id = before_query
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        return validate_id(id);
    }

    // 纯 ID。
    if s.contains(['/', '?', '#']) {
        return Err(SourceError::Unsupported(format!(
            "无法解析 bigo 房间号: {raw}"
        )));
    }
    validate_id(s)
}

// ---------------------------------------------------------------------------
// Cookie / Headers
// ---------------------------------------------------------------------------

/// 把平台配置里的 Cookie 规范成请求头值。
///
/// 只取 `uniqid`，绝不把 `_ga`/`tid`/`deviceId` 等无关 Cookie 带到 API 或
/// HLS CDN（对齐参考实现 `ParseCookie`）。取值形态收敛到
/// [`vigilrec_net::cookie::field`]（C10），这里只保留 bigo 自己的合法性校验。
fn cookie_header(raw: &str) -> Option<String> {
    let v = vigilrec_net::cookie::field(raw, "uniqid")?;
    valid_uniqid(&v).then(|| format!("uniqid={v}"))
}

fn valid_uniqid(v: &str) -> bool {
    !v.is_empty() && v.len() <= 16_000 && !v.contains([';', '\r', '\n', '\t', ' '])
}

/// 当前生效的网页根域（`platforms_cfg.bigo.extra.host` 可覆盖）。
fn page_origin(pc: Option<&vigilrec_config::PlatformConfig>) -> String {
    pc.and_then(|c| c.extra.get("host"))
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or(HOST_DEFAULT)
        .to_string()
}

/// 浏览器公共头（UA / Accept / 语言 / Origin / Client Hints / Fetch Metadata / Cookie）。
///
/// API、页面列表、HLS 三条链路只有 `accept` 与 `referer` 不同，公共部分抽在
/// 这里，避免两处各写一遍后漏掉某个 `sec-*` 头导致某条链路被 403。
fn browser_headers(
    pc: Option<&vigilrec_config::PlatformConfig>,
    accept: &str,
) -> Vec<(String, String)> {
    let lang = pc
        .map(|c| c.language.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LANG);
    let origin = page_origin(pc);
    let mut h = vec![
        ("user-agent".into(), UA.into()),
        ("accept".into(), accept.to_string()),
        ("accept-language".into(), lang.to_string()),
        ("origin".into(), origin),
        ("sec-ch-ua".into(), SEC_CH_UA.into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), SEC_CH_UA_PLATFORM.into()),
        ("sec-fetch-dest".into(), "empty".into()),
        ("sec-fetch-mode".into(), "cors".into()),
        ("sec-fetch-site".into(), "same-site".into()),
    ];
    if let Some(cookie) = pc.and_then(|c| cookie_header(&c.cookie)) {
        h.push(("cookie".into(), cookie));
    }
    h
}

/// API 请求头（对齐参考实现 `setRequestHeaders` 的关键项）。
fn api_headers(id: &str, pc: Option<&vigilrec_config::PlatformConfig>) -> Vec<(String, String)> {
    let mut h = browser_headers(pc, "application/json, text/plain, */*");
    h.push(("referer".into(), format!("{}/{id}", page_origin(pc))));
    h.push((
        "content-type".into(),
        "application/x-www-form-urlencoded;charset=UTF-8".into(),
    ));
    h
}

/// HLS 请求头（Referer/Origin/UA）。
///
/// 媒体 CDN 不需要账号 Cookie。参考实现录制时使用独立 guest client 并清空
/// Jar；这里也不能把 uniqid 发给 CDN，避免登录态泄露。
fn media_headers(id: &str, pc: Option<&vigilrec_config::PlatformConfig>) -> Vec<(String, String)> {
    let mut h = browser_headers(pc, "*/*");
    h.retain(|(k, _)| k != "cookie");
    h.push(("referer".into(), format!("{}/{id}", page_origin(pc))));
    h
}

/// 官网房间列表请求头：Referer 是首页根路径（不是某一房间页）。
fn list_headers(pc: Option<&vigilrec_config::PlatformConfig>) -> Vec<(String, String)> {
    let mut h = browser_headers(pc, "application/json, text/plain, */*");
    h.push(("referer".into(), format!("{}/", page_origin(pc))));
    h
}

fn urlencode(s: &str) -> String {
    vigilrec_net::percent_encode(s)
}

// ---------------------------------------------------------------------------
// API 结构
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct StudioResp {
    #[serde(default)]
    code: i64,
    /// 房间不存在/被风控时 `data` 可能是 `null`，不能直接反序列化成结构体。
    #[serde(default)]
    data: Option<StudioData>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StudioData {
    #[serde(default, deserialize_with = "de_i64_or_zero")]
    alive: i64,
    #[serde(default, deserialize_with = "de_string_lenient")]
    nick_name: String,
    #[serde(default, deserialize_with = "de_string_lenient")]
    nickname: String,
    #[serde(default, rename = "roomTopic", deserialize_with = "de_string_lenient")]
    room_topic: String,
    #[serde(default)]
    hls_src: Option<String>,
    /// 参考实现是 `[]string`；这里用 `Option` 容忍缺失/null。
    #[serde(default)]
    cdn_src: Option<Vec<String>>,
    #[serde(default)]
    avatar: Option<String>,
    /// 部分响应把头像放在 `data5`。
    #[serde(default)]
    data5: Option<String>,
    /// 更老的响应把头像放在 `ogImage`。
    #[serde(default, rename = "ogImage")]
    og_image: Option<String>,
    #[serde(default, rename = "needLogin", deserialize_with = "de_bool_or_false")]
    need_login: bool,
    /// 本次直播的房间号。主播重新开播时会变化，用于断流恢复时判断换房。
    /// 上游可能给字符串或数字，两种都要接受。
    #[serde(default, rename = "roomId", deserialize_with = "de_opt_id_string")]
    room_id: Option<String>,
    /// 主播 UID（Presence 兜底时也会用到）；同样兼容字符串/数字。
    #[serde(default, deserialize_with = "de_opt_u64")]
    uid: Option<u64>,
    /// iOS app 跳转链接：`bigolive://livevideoshow?roomid=...&uid=...`。
    /// studio 在 `alive=0` 时不下发 `roomId`，但 presence(`getUserInfoStudio`)
    /// 的这条链接里带着**真实频道号 roomid**，参考实现靠它补 `roomId`
    /// （`refs/bigo-live-recorder/internal/bigo/client.go:87-89` + `roomFromAppLink`）。
    #[serde(default, rename = "aliOSUrl")]
    alios_url: Option<String>,
}

impl StudioData {
    /// 主播名：`nick_name` / `nickname` 任一非空即返回；都没有就留空，
    /// **不拿房间号兜底**——数字房间号不是主播名，写进元数据后很难纠正。
    fn streamer(&self) -> String {
        for v in [&self.nick_name, &self.nickname] {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
        String::new()
    }

    fn cover(&self) -> Option<String> {
        for v in [&self.avatar, &self.data5, &self.og_image] {
            if let Some(v) = v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(v.to_string());
            }
        }
        None
    }

    fn hls_url(&self) -> Option<String> {
        self.hls_src
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn cdn_urls(&self) -> Vec<String> {
        self.cdn_src
            .as_ref()
            .map(|v| {
                v.iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// 官网在线房间列表
// ---------------------------------------------------------------------------

/// 官网 `/OInterface/getRegionList` 的兜底地区表（上游不可达时回落）与中文名
/// 翻译字典：地区清单本身运行时从官网接口动态拉取，未知新地区直接采用上游
/// `title`；这里只保留中文名与请求校验兜底，不再作为唯一真相。
///
/// 第一级（大洲代码）只用于前端联动分组，**不能**作为 `tab` 请求上游。
pub type BigoRegionGroup = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

pub const BIGO_REGION_GROUPS: &[BigoRegionGroup] = &[
    ("ALL", "全部地区", &[("ALL", "全部")]),
    (
        "AS",
        "亚洲",
        &[
            ("IN", "印度"),
            ("ID", "印尼"),
            ("VN", "越南"),
            ("TH", "泰国"),
            ("SA", "沙特"),
            ("MY", "马来西亚"),
            ("PH", "菲律宾"),
            ("PK", "巴基斯坦"),
            ("IQ", "伊拉克"),
            ("KH", "柬埔寨"),
            ("BD", "孟加拉"),
            ("CN", "中国"),
            ("TW", "台湾"),
            ("KW", "科威特"),
            ("KR", "韩国"),
            ("KZ", "哈萨克斯坦"),
            ("NP", "尼泊尔"),
            ("AE", "阿联酋"),
            ("TR", "土耳其"),
            ("JP", "日本"),
            ("SG", "新加坡"),
            ("HK", "香港"),
            ("QA", "卡塔尔"),
            ("LA", "老挝"),
            ("JO", "约旦"),
            ("OM", "阿曼"),
            ("KG", "吉尔吉斯斯坦"),
            ("BN", "文莱"),
            ("LB", "黎巴嫩"),
            ("BH", "巴林"),
            ("IR", "伊朗"),
            ("PS", "巴勒斯坦"),
            ("AZ", "阿塞拜疆"),
            ("IL", "以色列"),
            ("CY", "塞浦路斯"),
            ("AM", "亚美尼亚"),
            ("AF", "阿富汗"),
            ("MO", "澳门"),
            ("GE", "格鲁吉亚"),
            ("LK", "斯里兰卡"),
            ("YE", "也门"),
            ("UZ", "乌兹别克斯坦"),
            ("TJ", "塔吉克斯坦"),
            ("MV", "马尔代夫"),
            ("MM", "缅甸"),
        ],
    ),
    (
        "AM",
        "美洲",
        &[
            ("US", "美国"),
            ("BR", "巴西"),
            ("MX", "墨西哥"),
            ("CA", "加拿大"),
            ("AR", "阿根廷"),
            ("CO", "哥伦比亚"),
            ("PE", "秘鲁"),
            ("EC", "厄瓜多尔"),
            ("CL", "智利"),
            ("BO", "玻利维亚"),
            ("NI", "尼加拉瓜"),
            ("DO", "多米尼加"),
            ("GT", "危地马拉"),
            ("CR", "哥斯达黎加"),
            ("PA", "巴拿马"),
            ("PR", "波多黎各"),
            ("VE", "委内瑞拉"),
        ],
    ),
    (
        "EU",
        "欧洲",
        &[
            ("RU", "俄罗斯"),
            ("DE", "德国"),
            ("GB", "英国"),
            ("FR", "法国"),
            ("RO", "罗马尼亚"),
            ("BY", "白俄罗斯"),
            ("UA", "乌克兰"),
            ("SE", "瑞典"),
            ("IT", "意大利"),
            ("ES", "西班牙"),
            ("PT", "葡萄牙"),
            ("NL", "荷兰"),
            ("GR", "希腊"),
            ("CH", "瑞士"),
            ("AT", "奥地利"),
            ("NO", "挪威"),
            ("BE", "比利时"),
            ("IE", "爱尔兰"),
            ("FI", "芬兰"),
            ("BG", "保加利亚"),
        ],
    ),
    (
        "AF",
        "非洲",
        &[
            ("EG", "埃及"),
            ("MA", "摩洛哥"),
            ("DZ", "阿尔及利亚"),
            ("LY", "利比亚"),
            ("TN", "突尼斯"),
            ("SD", "苏丹"),
            ("CI", "科特迪瓦"),
        ],
    ),
    ("OC", "大洋洲", &[("AU", "澳大利亚"), ("NZ", "新西兰")]),
];

/// 全部合法地区代码（含 `ALL`），从 [`BIGO_REGION_GROUPS`] 派生，禁止再维护第二份白名单。
pub fn bigo_room_tab_codes() -> impl Iterator<Item = &'static str> {
    BIGO_REGION_GROUPS
        .iter()
        .flat_map(|(_, _, tabs)| tabs.iter().map(|(code, _)| *code))
}

/// 运行时动态地区分组（来自 `/OInterface/getRegionList`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigoRegionsGroup {
    pub id: String,
    pub label: String,
    pub regions: Vec<BigoRegionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigoRegionEntry {
    pub code: String,
    pub label: String,
}

/// 上游地区列表不可达时的回落：把内置兜底表转成同样的动态结构。
pub fn bigo_region_fallback_groups() -> Vec<BigoRegionsGroup> {
    BIGO_REGION_GROUPS
        .iter()
        .map(|(id, label, tabs)| BigoRegionsGroup {
            id: (*id).to_string(),
            label: (*label).to_string(),
            regions: tabs
                .iter()
                .map(|(code, name)| BigoRegionEntry {
                    code: (*code).to_string(),
                    label: (*name).to_string(),
                })
                .collect(),
        })
        .collect()
}

fn localized_continent_label(id: &str, fallback: &str) -> String {
    BIGO_REGION_GROUPS
        .iter()
        .find(|(gid, _, _)| *gid == id)
        .map(|(_, label, _)| (*label).to_string())
        .unwrap_or_else(|| fallback.trim().to_string())
}

fn localized_region_label(code: &str, fallback: &str) -> String {
    BIGO_REGION_GROUPS
        .iter()
        .flat_map(|(_, _, tabs)| tabs.iter())
        .find(|(cid, _)| *cid == code)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| fallback.trim().to_string())
}

#[derive(Debug, Default, Deserialize)]
struct RegionListResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<RegionListData>,
}

#[derive(Debug, Default, Deserialize)]
struct RegionListData {
    #[serde(default)]
    tabs: Vec<RegionTabNode>,
}

#[derive(Debug, Default, Deserialize)]
struct RegionTabNode {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default, rename = "subTabs")]
    sub_tabs: Vec<RegionTabNode>,
}

/// 解析 `/OInterface/getRegionList` 响应为「大洲 → 地区」两级；固定在最前补
/// 「全部地区（ALL）」，与旧静态表的默认行为保持一致。
fn parse_region_groups(body: &[u8]) -> Result<Vec<BigoRegionsGroup>, SourceError> {
    let parsed: RegionListResp = serde_json::from_slice(body)
        .map_err(|e| SourceError::Upstream(format!("BIGO 地区列表解析失败: {e}")))?;
    if parsed.code != 0 {
        return Err(SourceError::Upstream(format!(
            "BIGO 地区列表 code={}",
            parsed.code
        )));
    }
    let Some(data) = parsed.data else {
        return Err(SourceError::Upstream("BIGO 地区列表缺少 data".into()));
    };
    let mut groups = vec![BigoRegionsGroup {
        id: "ALL".into(),
        label: "全部地区".into(),
        regions: vec![BigoRegionEntry {
            code: "ALL".into(),
            label: "全部".into(),
        }],
    }];
    for g in data.tabs {
        let gid = g.id.trim().to_ascii_uppercase();
        let gtit = g.title.trim();
        if gid.is_empty() || gid == "ALL" {
            continue;
        }
        let mut regions = Vec::new();
        for sub in g.sub_tabs {
            let code = sub.id.trim().to_ascii_uppercase();
            if code.is_empty() || code == "ALL" {
                continue;
            }
            let label = localized_region_label(&code, &sub.title);
            if label.is_empty() {
                continue;
            }
            regions.push(BigoRegionEntry { code, label });
        }
        if regions.is_empty() {
            continue;
        }
        groups.push(BigoRegionsGroup {
            id: gid.clone(),
            label: localized_continent_label(&gid, gtit),
            regions,
        });
    }
    if groups.len() <= 1 {
        return Err(SourceError::Upstream("BIGO 地区列表为空".into()));
    }
    Ok(groups)
}

/// 运行时动态地区分组（`GET /OInterface/getRegionList`，300s 缓存）。
impl Bigo {
    pub async fn region_groups(ctx: &AdapterCtx) -> Result<Vec<BigoRegionsGroup>, SourceError> {
        region_cache()
            .get_or_load("regions", || fetch_region_groups(ctx))
            .await
    }
}

static REGION_CACHE: OnceLock<ListCache<Vec<BigoRegionsGroup>>> = OnceLock::new();
const REGION_TTL: Duration = Duration::from_secs(300);

fn region_cache() -> &'static ListCache<Vec<BigoRegionsGroup>> {
    REGION_CACHE.get_or_init(|| ListCache::new(REGION_TTL, crate::adapters::list_cache::MAX_STALE))
}

async fn fetch_region_groups(ctx: &AdapterCtx) -> Result<Vec<BigoRegionsGroup>, SourceError> {
    let url = format!("{API_BASE}/OInterface/getRegionList");
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    wait_turn().await;
    let resp = api
        .get(&url, &list_headers(ctx.platform_cfg()))
        .await
        .map_err(SourceError::Network)?;
    if !resp.is_success() {
        if matches!(resp.status, 429 | 403) {
            return Err(rate_limited(&resp, "地区列表").await);
        }
        return Err(SourceError::Upstream(format!(
            "BIGO 地区列表接口返回 HTTP {}",
            resp.status
        )));
    }
    parse_region_groups(&resp.body)
}

/// 官网列表只给一页，实测 `fetchNum` 约 50~58 条封顶，没有 page/offset/cursor。
/// 用 100 让上游尽量给满，同时保留上限，避免上游改动后把整包数据塞进响应。
const BIGO_ROOM_FETCH_NUM: usize = 100;

/// 官网在线房间（`/OInterfaceWeb/vedioList/5` 的一项）。
///
/// `room_id` 是公开房间号（`bigo_id`），不是登录态的 `owner`/`sid`，
/// 前端用它拼 `https://www.bigo.tv/<room_id>` 建房间。
#[derive(Debug, Clone, Serialize)]
pub struct BigoRoom {
    pub room_id: u64,
    pub name: String,
    pub title: String,
    pub cover: String,
    pub online: bool,
    pub viewers: u64,
    /// 是否上锁房间（付费/密码房），前端可忽略。
    pub locked: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RoomListResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<RoomListData>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RoomListData {
    #[serde(default, rename = "resCode", deserialize_with = "de_string_lenient")]
    res_code: String,
    /// 只有数组才算合法；`null` 与对象都会在这里被当作上游结构变化。
    #[serde(default)]
    data: Option<Vec<RoomListItem>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RoomListItem {
    /// 实测是字符串，但容忍数字形态，避免上游换类型时整个列表报错。
    #[serde(default, deserialize_with = "de_id_string")]
    bigo_id: String,
    #[serde(default, deserialize_with = "de_string_lenient")]
    nick_name: String,
    #[serde(default, deserialize_with = "de_string_lenient")]
    room_topic: String,
    #[serde(default, deserialize_with = "de_u64_or_zero")]
    user_count: u64,
    #[serde(default, deserialize_with = "de_string_lenient")]
    cover_m: String,
    #[serde(default, deserialize_with = "de_string_lenient")]
    cover_l: String,
    #[serde(default, deserialize_with = "de_string_lenient")]
    data1: String,
    #[serde(default, deserialize_with = "de_i64_or_zero")]
    is_locked: i64,
}

/// `bigo_id` 兼容字符串/数字两种上游形态。
fn de_id_string<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => Ok(s.trim().to_string()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Null => Ok(String::new()),
        _ => Err(D::Error::custom("bigo_id 类型非法")),
    }
}

/// 展示字符串：字符串/数字/`null` 都接受，其它形态报错。
///
/// BIGO 不同地区下发的字段完整度不一致（实测部分地区 `nick_name` /
/// `room_topic` / `cover_*` 直接给 `null`），用普通 `String` 会让**整个列表**
/// 解析失败，所以展示字段一律走这个宽松版本，`null` 落成空串。
fn de_string_lenient<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(s.trim().to_string()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Null => Ok(String::new()),
        _ => Err(D::Error::custom("字符串字段类型非法")),
    }
}

/// 计数类字段：数字/数字字符串/`null` 都接受，非法值当 0。
fn de_u64_or_zero<'de, D>(d: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_u64().unwrap_or(0),
        serde_json::Value::String(s) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    })
}

/// 整数类字段：数字/数字字符串/`null` 都接受，非法值当 0。
fn de_i64_or_zero<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_i64().unwrap_or(0),
        serde_json::Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    })
}

/// 布尔字段：`true`/`false`/0/1/`null` 都接受，其它当 false。
fn de_bool_or_false<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Bool(b) => b,
        serde_json::Value::Number(n) => n.as_i64().is_some_and(|v| v != 0),
        serde_json::Value::String(s) => matches!(s.trim(), "1" | "true" | "True"),
        _ => false,
    })
}

/// `Option<String>`：字符串/数字都接受，`null`/缺失为 `None`。
fn de_opt_id_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => {
            let s = s.trim();
            Ok((!s.is_empty()).then(|| s.to_string()))
        }
        serde_json::Value::Number(n) => Ok(Some(n.to_string())),
        serde_json::Value::Null => Ok(None),
        _ => Err(D::Error::custom("roomId 类型非法")),
    }
}

/// `Option<u64>`：数字或数字字符串都接受，`null`/缺失/非法为 `None`。
fn de_opt_u64<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    })
}

impl Bigo {
    /// 拉官网在线房间列表（`GET /OInterfaceWeb/vedioList/5`）。
    ///
    /// 与 `probe` 的 `getInternalStudioInfo` 是两条链路：这个只给前端「选房间」
    /// 用，不参与取流；所以只要求 `code=0` 且 `data.resCode="0"`，不判活。
    pub async fn list_rooms(ctx: &AdapterCtx, tab: &str) -> Result<Vec<BigoRoom>, SourceError> {
        let tab = tab.trim();
        let known_static = bigo_room_tab_codes().any(|code| code == tab);
        // 动态地区列表可能含上游新增代码：已缓存过动态清单时一并认。
        let known_dynamic = region_cache().peek("regions").await.is_some_and(|groups| {
            groups
                .iter()
                .any(|g| g.regions.iter().any(|r| r.code == tab))
        });
        if !known_static && !known_dynamic {
            return Err(SourceError::Unsupported(format!(
                "未知 BIGO 地区: {tab}（可用分类以官网地区列表为准）"
            )));
        }
        // 统一缓存：同地区 60s 内直读；过期必回源（准）；失败才退旧快照（快）。
        list_cache()
            .get_or_load(tab, || list_rooms_uncached(ctx, tab))
            .await
    }
}

/// BIGO 列表缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按地区缓存 60s。
static LIST_CACHE: OnceLock<crate::adapters::list_cache::ListCache<Vec<BigoRoom>>> =
    OnceLock::new();
const LIST_TTL: Duration = Duration::from_secs(60);

fn list_cache() -> &'static crate::adapters::list_cache::ListCache<Vec<BigoRoom>> {
    LIST_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

/// 不带缓存的列表拉取（统一缓存的回源实现）。
async fn list_rooms_uncached(ctx: &AdapterCtx, tab: &str) -> Result<Vec<BigoRoom>, SourceError> {
    let url = format!(
        "{API_BASE}/OInterfaceWeb/vedioList/5?tabType={}&fetchNum={BIGO_ROOM_FETCH_NUM}",
        urlencode(tab)
    );
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    wait_turn().await;
    let resp = api
        .get(&url, &list_headers(ctx.platform_cfg()))
        .await
        .map_err(SourceError::Network)?;
    if !resp.is_success() {
        if matches!(resp.status, 429 | 403) {
            return Err(rate_limited(&resp, "列表接口").await);
        }
        return Err(SourceError::Upstream(format!(
            "BIGO 列表接口返回 HTTP {}",
            resp.status
        )));
    }

    let parsed: RoomListResp = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("BIGO 列表响应解析失败: {e}")))?;
    if parsed.code != 0 {
        return Err(SourceError::Upstream(format!(
            "BIGO 列表接口 code={}",
            parsed.code
        )));
    }
    let data = parsed
        .data
        .ok_or_else(|| SourceError::Upstream("BIGO 列表响应缺少 data".into()))?;
    // resCode=1 表示该地区当前没有在播房间（如澳门/新西兰），不是接口故障。
    // 直接返回空列表，让前端显示「共 0 个」，而不是弹一条上游错误。
    if data.res_code != "0" && data.res_code != "1" {
        return Err(SourceError::Upstream(format!(
            "BIGO 列表接口 resCode={}",
            data.res_code
        )));
    }
    let items = match data.data {
        Some(items) => items,
        None if data.res_code == "1" => Vec::new(),
        None => return Err(SourceError::Upstream("BIGO 列表 data 不是数组".into())),
    };

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len().min(BIGO_ROOM_FETCH_NUM));
    for it in items {
        let Ok(id) = it.bigo_id.trim().parse::<u64>() else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        let cover = [&it.cover_m, &it.data1, &it.cover_l]
            .into_iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        out.push(BigoRoom {
            room_id: id,
            name: it.nick_name.trim().to_string(),
            title: it.room_topic.trim().to_string(),
            cover,
            online: true,
            viewers: it.user_count,
            locked: it.is_locked != 0,
        });
        if out.len() >= BIGO_ROOM_FETCH_NUM {
            break;
        }
    }
    Ok(out)
}

fn map_post_error(e: vigilrec_net::NetError) -> SourceError {
    match &e {
        vigilrec_net::NetError::Status { status, .. } => match *status {
            429 | 403 => SourceError::RateLimited {
                message: format!("BIGO 限流（HTTP {status}）"),
                retry_after: None,
            },
            _ => SourceError::Upstream(format!("BIGO API 返回 HTTP {status}")),
        },
        _ => SourceError::Network(e),
    }
}

/// 是否为可用的 http(s) 播放地址（无内嵌凭据）。
fn playable_url(raw: &str) -> Option<&str> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(s)
}

/// 从 BIGO 的 iOS app 跳转链接里解析真实频道号（roomid）。
///
/// 对齐参考实现 `roomFromAppLink`
/// （`refs/bigo-live-recorder/internal/bigo/client.go:95-110`）：
/// 链接形如 `bigolive://livevideoshow?roomid=...&uid=...`。
/// 只有在 `uid` 与响应里的主播 uid 一致、`roomid` 能解析成非 0 时才算数，
/// 防止拿到「不是当前这间房」的频道号。
fn room_from_app_link(address: &str, uid: u64) -> Option<String> {
    let s = address.trim();
    let rest = s.strip_prefix("bigolive://")?;
    // 分隔 scheme://host?query 三段：host 必须 livevideoshow。
    let (host, query) = rest.split_once('?')?;
    if !host.eq_ignore_ascii_case("livevideoshow") || uid == 0 {
        return None;
    }
    let mut link_uid: Option<u64> = None;
    let mut link_room: Option<u64> = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        // 查询值里的 %xx 极少见，但 urlencode 过的也兼容；数值只含 ASCII 数字，
        // 无需完整 percent-decode，直接解析即可。
        match k {
            "uid" => link_uid = v.parse::<u64>().ok(),
            "roomid" => link_room = v.parse::<u64>().ok(),
            _ => {}
        }
    }
    if link_uid != Some(uid) {
        return None;
    }
    // roomid 是 64 位频道号，低 32 位才是 pJoin 的 sid；这里返回原始十进制字符串，
    // 由 resolve 处统一 `parse::<u64>()` 后再取低 32 位。
    link_room.filter(|v| *v != 0).map(|v| v.to_string())
}

/// 合并 `pJoin.extra.hls` 与探测得到的 `hls_src + cdn_src`，去重保序。
fn playback_candidates(
    extra_hls: Option<&str>,
    hls: &Option<String>,
    cdn: &[String],
) -> Vec<String> {
    let mut out = pick_playback_urls(extra_hls, &[]);
    for url in pick_playback_urls(hls.as_deref(), cdn) {
        if !out.iter().any(|existing| existing == &url) {
            out.push(url);
        }
        if out.len() == 8 {
            break;
        }
    }
    out
}

/// `hls_src + cdn_src` 去重后的候选清单（最多 8 条，对齐参考 `Stream.URLs()`）。
///
/// 只要存在 m3u8，就不把非 m3u8 的 CDN 地址混进来——HlsPlan 的消费方按
/// HLS 清单解析，塞一个 mp4 进去只会在第一轮就报解析失败。
fn pick_playback_urls(hls: Option<&str>, cdn: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in hls
        .into_iter()
        .map(str::trim)
        .chain(cdn.iter().map(|s| s.trim()))
    {
        let Some(url) = playable_url(raw) else {
            continue;
        };
        if !out.iter().any(|existing| existing == url) {
            out.push(url.to_string());
        }
        if out.len() == 8 {
            break;
        }
    }
    let has_m3u8 = out
        .iter()
        .any(|url| url.to_ascii_lowercase().contains(".m3u8"));
    if has_m3u8 {
        out.retain(|url| url.to_ascii_lowercase().contains(".m3u8"));
    }
    out
}

impl Bigo {
    /// Presence 兜底：`getUserInfoStudio` 在 needLogin 时也能返回 alive/uid。
    ///
    /// 与 studio 接口共用 API 腿和 Cookie；失败不覆盖调用方已有的字段。
    async fn presence(
        ctx: &AdapterCtx,
        site_id: &str,
        pc: Option<&vigilrec_config::PlatformConfig>,
    ) -> Result<StudioData, SourceError> {
        let url = format!(
            "{API_BASE}/OUserCenter/getUserInfoStudio?bigoId={}",
            urlencode(site_id)
        );
        let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        wait_turn().await;
        let resp = api
            .get(&url, &api_headers(site_id, pc))
            .await
            .map_err(map_post_error)?;
        if !resp.is_success() {
            if matches!(resp.status, 429 | 403) {
                return Err(rate_limited(&resp, "Presence").await);
            }
            return Err(match resp.status {
                401 => SourceError::Auth("BIGO Presence 鉴权失败".into()),
                _ => SourceError::Upstream(format!("BIGO Presence 返回 HTTP {}", resp.status)),
            });
        }
        let parsed: StudioResp = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("BIGO Presence 解析失败: {e}")))?;
        if parsed.code != 0 {
            return Err(SourceError::Upstream(format!(
                "BIGO Presence code={}",
                parsed.code
            )));
        }
        parsed
            .data
            .ok_or_else(|| SourceError::Upstream("BIGO Presence 缺少 data".into()))
    }
}

// ---------------------------------------------------------------------------
// SourceAdapter
// ---------------------------------------------------------------------------

#[async_trait]
impl SourceAdapter for Bigo {
    fn name(&self) -> &'static str {
        "bigo"
    }

    fn matches(&self, url: &str) -> bool {
        host_of(url).is_some_and(is_bigo_host)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let site_id = parse_site_id(room.url)?;
        let pc = ctx.platform_cfg();
        let has_cookie = pc.and_then(|c| cookie_header(&c.cookie)).is_some();

        let form = format!(
            "siteId={}&verify=&token=&isEncrypt=0&supportHevc=0",
            urlencode(&site_id)
        );
        let url = format!("{API_BASE}/studio/getInternalStudioInfo");
        let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        wait_turn().await;
        let resp = match api
            .post(&url, &api_headers(&site_id, pc), form.into_bytes())
            .await
        {
            Ok(r) => r,
            Err(e) => match map_post_error(e) {
                // 429/403 限流落成状态「限流中」，面板可见并走限流退避。
                SourceError::RateLimited { .. } => {
                    return Ok(Probe::offline(site_id.clone(), LiveStatus::RateLimited));
                }
                // 上游非 2xx/5xx 属于「无法判定」：落 unknown，不挂红字、不计熔断。
                SourceError::Upstream(msg) => {
                    tracing::debug!(error = %msg, "BIGO 探测无法判定，落 unknown");
                    return Ok(Probe::offline(site_id.clone(), LiveStatus::Unknown));
                }
                other => return Err(other),
            },
        };
        if !resp.is_success() {
            if matches!(resp.status, 429 | 403) {
                // 仍触发全局冷却惩罚（对齐 refs 403/429 同冷却），再以状态返回。
                let _ = rate_limited(&resp, "API").await;
                return Ok(Probe::offline(site_id.clone(), LiveStatus::RateLimited));
            }
            // 404 **不判删号**（docs/04 §4 bigo 行）：BIGO 没有权威的「房间不存在」
            // 字段，落 unknown 保留上次状态，避免一次上游抽风把房间永久摘掉或误判离线。
            tracing::debug!(status = resp.status, "BIGO API 非 2xx，落 unknown");
            return Ok(Probe::offline(site_id.clone(), LiveStatus::Unknown));
        }

        let parsed: StudioResp = match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "BIGO 响应解析失败，落 unknown");
                return Ok(Probe::offline(site_id.clone(), LiveStatus::Unknown));
            }
        };
        if parsed.code != 0 {
            tracing::debug!(code = parsed.code, "BIGO API 业务码非 0，落 unknown");
            return Ok(Probe::offline(site_id.clone(), LiveStatus::Unknown));
        }

        let Some(mut data) = parsed.data else {
            tracing::debug!("BIGO 响应缺少 data，落 unknown");
            return Ok(Probe::offline(site_id.clone(), LiveStatus::Unknown));
        };

        // studio 接口把 alive/uid/roomId 置空有两种情况：
        //   1) needLogin=true（无 Cookie / Cookie 失效）——参考实现会调 Presence 兜底；
        //   2) needLogin=false 但 alive=0——实测携带「网页端有效但 studio 降级」的
        //      Cookie 时，studio 会返回 needLogin=false + alive=0 + roomId=0，
        //      而 presence(`getUserInfoStudio`) 仍能拿到 alive=1/roomStatus=6，
        //      并且真实频道号 roomid 藏在它的 `aliOSUrl` 里。
        // 参考实现只在 needLogin 时兜底，所以带降级 Cookie 会把在播房间误判离线
        // （本项目历史 bug，前端显示「离线」+ 录不了）。因此只要 studio 判「不在播」
        // （alive!=1）就再用 presence 复核一次。
        if data.need_login || data.alive != 1 {
            match Self::presence(ctx, &site_id, pc).await {
                Ok(presence) => {
                    // 先合并 uid（补 roomId 要用主播 uid 校验 link 归属）。
                    if data.uid.is_none() {
                        data.uid = presence.uid;
                    }
                    if data.alive != 1 {
                        data.alive = presence.alive;
                    }
                    // roomId 补全：studio 常给 0/空，presence 的 `aliOSUrl` 带真实频道号。
                    // 对齐参考 `roomFromAppLink`：校验 link 里的 uid 与主播 uid 一致。
                    let need_room = data
                        .room_id
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(|v| v.is_empty() || v == "0");
                    if need_room {
                        let uid = data.uid.or(presence.uid).unwrap_or(0);
                        let from_link = presence
                            .alios_url
                            .as_deref()
                            .and_then(|url| room_from_app_link(url, uid));
                        data.room_id = from_link.or(presence.room_id).or(data.room_id.take());
                    }
                    // 上游 studio 接口在 needLogin 时把昵称/头像清空，而 presence
                    // （`getUserInfoStudio`）通常仍带 `nickname`/`ogImage`。这是离线
                    // 房间能显示真实主播名和封面的关键，不能只看 `nick_name`。
                    if data.nick_name.trim().is_empty() && data.nickname.trim().is_empty() {
                        if !presence.nick_name.trim().is_empty() {
                            data.nick_name = presence.nick_name;
                        } else {
                            data.nickname = presence.nickname;
                        }
                    }
                    if data.room_topic.trim().is_empty() {
                        data.room_topic = presence.room_topic;
                    }
                    let studio_has_cover = [&data.avatar, &data.data5, &data.og_image]
                        .into_iter()
                        .any(|v| v.as_deref().is_some_and(|s| !s.trim().is_empty()));
                    if !studio_has_cover {
                        data.avatar = presence.og_image.or(presence.avatar);
                    }
                }
                Err(err) => {
                    if matches!(err, SourceError::RateLimited { .. }) {
                        return Ok(Probe::offline(site_id.clone(), LiveStatus::RateLimited));
                    }
                    tracing::warn!(
                        site_id = %site_id,
                        error = %err,
                        "BIGO Presence 兜底失败，本次只能按 studio 的 alive 判断"
                    );
                }
            }
        }

        let streamer = data.streamer();
        let cover = data.cover();
        let hls = data.hls_url();
        let cdn = data.cdn_urls();

        // needLogin 房间没有 uniqid 时，API 仍会返回 200/needLogin=true，
        // 静默当离线会让用户反复等一个永远不会开播的房间：落成「需登录」状态。
        if data.need_login && !has_cookie {
            return Ok(Probe {
                status: LiveStatus::AuthRequired,
                raw_status: Some("needLogin=1".into()),
                flags: crate::types::ProbeFlags::NONE,
                title: data.room_topic.trim().to_string(),
                streamer,
                cover,
                opaque: None,
            });
        }

        // 先判在线，再判播放地址：离线房间没有地址是正常的，不该报成凭据错误。
        // 离线也带回 presence 的主播名/标题/头像，运行态元数据才能持续维护，
        // 列表不会退化成纯房间号。
        if data.alive != 1 {
            return Ok(Probe {
                status: LiveStatus::Offline,
                raw_status: Some(format!("alive={}", data.alive)),
                flags: crate::types::ProbeFlags::NONE,
                title: data.room_topic.trim().to_string(),
                streamer,
                cover,
                opaque: None,
            });
        }

        // 主播在线（alive=1）但 studio 无 hls/cdn：这在 BIGO 很常见——网页 studio
        // 对很多房根本不下发网页播放地址，真实流只能走原生 pJoin（resolve 阶段）。
        // 所以这里**不能**判探测失败，否则在线态显示不出来、录制入口直接关死。
        // 只要还有 roomId（或 presence 已补到）就照常返回 live=true，让 resolve
        // 去走原生取流；若连 roomId/地址都没有，才在 resolve 里报「无地址」。
        let has_native_hint = data
            .room_id
            .as_deref()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some_and(|v| v != 0);
        if hls.is_none() && cdn.is_empty() && !has_native_hint {
            if data.need_login {
                return Ok(Probe {
                    status: LiveStatus::AuthRequired,
                    raw_status: Some("needLogin=1".into()),
                    flags: crate::types::ProbeFlags::NONE,
                    title: data.room_topic.trim().to_string(),
                    streamer,
                    cover,
                    opaque: None,
                });
            }
            // 在线但没有任何地址/roomId：本端无法判定是否可播，落 unknown
            // 保留上次状态，避免每轮挂红字并计入平台熔断。
            return Ok(Probe {
                status: LiveStatus::Unknown,
                raw_status: Some("alive=1,no_url".into()),
                flags: crate::types::ProbeFlags::NONE,
                title: data.room_topic.trim().to_string(),
                streamer,
                cover,
                opaque: None,
            });
        }

        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some(format!("alive={}", data.alive)),
            flags: crate::types::ProbeFlags::NONE,
            title: data.room_topic,
            streamer,
            cover,
            opaque: Some(ProbeData(serde_json::json!({
                "site_id": site_id,
                "room_id": data.room_id,
                "uid": data.uid,
                "hls_src": hls,
                "cdn_src": cdn,
            }))),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("BIGO probe 缺少 opaque".into()))?;
        let site_id = data
            .0
            .get("site_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let hls = data
            .0
            .get("hls_src")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let cdn: Vec<String> = data
            .0
            .get("cdn_src")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let room_id = data
            .0
            .get("room_id")
            .and_then(|v| v.as_str())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v != 0);
        let owner_uid = data
            .0
            .get("uid")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v != 0);

        // 先尝试原生原画（pJoinChannel）。普通房失败再回退网页 HLS；
        // 多嘉宾房绝不能拿网页混流顶替（参考 `OriginStream`）。
        let mut hls_hint = hls.clone();
        let web_first = web_first_enabled(ctx.platform_cfg());
        // 网页优先模式下先把原生票据查出来做兜底候选：pJoin 的 extra.hls 往往
        // 能补出 studio 没下发的网页地址，所以查询本身仍要做，只是不立即采用
        // 原生媒体。
        let mut native_candidate: Option<NativePlan> = None;
        if let (Some(room_id), Some(owner_uid), Some(fingerprint)) =
            (room_id, owner_uid, native_fingerprint(ctx))
        {
            if let Some(hub) = native_hub(ctx).await {
                match vigilrec_bigo::query_native_channel(&hub, room_id).await {
                    Ok(channel) => {
                        if let Some(extra_hls) = channel
                            .extra
                            .get("hls")
                            .map(|s| s.trim())
                            .filter(|s| playable_url(s).is_some())
                        {
                            hls_hint = Some(extra_hls.to_string());
                        }
                        // 404 只是「该房没有原生媒体通道」，不是房间不存在/离线：
                        // 继续走网页播放候选（hls_hint 与网页地址仍可用）。
                        if channel.code != 200 {
                            tracing::warn!(
                                code = channel.code,
                                "BIGO 原生媒体通道拒绝请求，回退网页播放"
                            );
                        } else {
                            let kind = channel.room_kind();
                            if kind.is_multi_guest() {
                                // 多嘉宾房把每个发言人当独立流，网页混流不可信，
                                // 强制原生分轨（docs/04 §4）。
                                if !guest_ready(&channel) {
                                    return Err(SourceError::Upstream(
                                        "BIGO 多嘉宾房必须使用原生取流，但平台未下发完整媒体票据"
                                            .into(),
                                    ));
                                }
                                return Ok(StreamPlan::NativeGuest(NativeGuestPlan {
                                    channel,
                                    owner_uid,
                                    kind: match kind {
                                        RoomKind::AudioMultiGuest => GuestKind::Audio,
                                        _ => GuestKind::Hybrid,
                                    },
                                    // 与单流同因：原生媒体按源 IP 限地域，必须走 api 腿。
                                    proxy: ProxyLeg::Api,
                                }));
                            }
                            if native_ready(&channel) {
                                let plan = NativePlan {
                                    channel,
                                    owner_uid,
                                    // 原生媒体必须走 api 腿代理：BIGO 媒体服务器按源
                                    // IP 限地域，直连必超时/被取消（与 Linkd 同因）。
                                    proxy: ProxyLeg::Api,
                                };
                                if !web_first {
                                    return Ok(StreamPlan::Native(plan));
                                }
                                native_candidate = Some(plan);
                            }
                        }
                    }
                    Err(BigoError::InvalidSession) => {
                        mark_native_auth_failed(&fingerprint).await;
                        tracing::warn!("BIGO 票据身份无效，本轮回退网页播放");
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "BIGO 原生取流查询失败，回退网页播放");
                    }
                }
            }
        }

        let candidates = playback_candidates(hls_hint.as_deref(), &hls, &cdn);
        let url = candidates.first().cloned();
        if let (true, Some(url)) = (web_first, url.clone()) {
            tracing::info!(
                site_id = %site_id,
                "BIGO 网页优先：使用网页播放地址录制，原生票据仅作兜底"
            );
            let alternates = candidates.into_iter().skip(1).collect();
            // 单连接顺序拉片，见下方网页兜底分支的同名注释。
            return Ok(StreamPlan::Hls(HlsPlan {
                single_connection: true,
                url,
                alternates,
                headers: media_headers(site_id, ctx.platform_cfg()),
                proxy: ProxyLeg::Cdn,
                keys: HlsKeys::PLAIN,
                variant: VariantPolicy::HighestBitrate,
            }));
        }
        if let Some(plan) = native_candidate {
            tracing::warn!(
                site_id = %site_id,
                "BIGO 网页播放地址缺失，回退原生取流"
            );
            return Ok(StreamPlan::Native(plan));
        }
        let url = url.ok_or_else(|| SourceError::Upstream("BIGO 播放地址为空或非法".into()))?;
        let alternates = candidates.into_iter().skip(1).collect();

        // 网页 HLS 走单连接顺序拉片（对齐 `refs/bigo-live-recorder` 的
        // `hlsReader.read`：逐片 `readHLSSegment` 后顺序发给下游，无并发预取）。
        Ok(StreamPlan::Hls(HlsPlan {
            single_connection: true,
            url,
            alternates,
            headers: media_headers(site_id, ctx.platform_cfg()),
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: VariantPolicy::HighestBitrate,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex;

    use vigilrec_net::{Headers, HttpResponse, NetError};

    use super::*;

    #[test]
    fn web_first_switch_only_enables_on_explicit_false_values() {
        assert!(!web_first_enabled(None), "未配置时保持原生优先");

        let mut pc = vigilrec_config::PlatformConfig::default();
        pc.extra.insert("native".into(), "true".into());
        assert!(!web_first_enabled(Some(&pc)));

        for value in ["false", "FALSE", "0", "off", "no"] {
            pc.extra.insert("native".into(), value.into());
            assert!(web_first_enabled(Some(&pc)), "{value} 应启用网页优先");
        }
    }

    #[derive(Debug, Default)]
    struct SeenPost {
        url: String,
        headers: Headers,
        body: String,
    }

    #[derive(Debug, Default)]
    struct SeenGet {
        url: String,
        headers: Headers,
    }

    struct FakeBigo {
        status: u16,
        body: Vec<u8>,
        get_body: Vec<u8>,
        posts: Mutex<Vec<SeenPost>>,
        gets: Mutex<Vec<SeenGet>>,
    }

    impl FakeBigo {
        fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                body: body.into(),
                get_body: Vec::new(),
                posts: Mutex::new(Vec::new()),
                gets: Mutex::new(Vec::new()),
            }
        }

        /// 给 GET 链路设置响应体（空表示「不该被 GET」）。
        fn with_get(mut self, body: impl Into<Vec<u8>>) -> Self {
            self.get_body = body.into();
            self
        }
    }

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for FakeBigo {
        async fn get(&self, url: &str, headers: &Headers) -> Result<HttpResponse, NetError> {
            self.gets.lock().unwrap().push(SeenGet {
                url: url.to_string(),
                headers: headers.clone(),
            });
            if self.get_body.is_empty() {
                return Err(NetError::Request("unused".into()));
            }
            Ok(HttpResponse {
                status: self.status,
                body: self.get_body.clone(),
                headers: Vec::new(),
            })
        }

        async fn post(
            &self,
            url: &str,
            headers: &Headers,
            body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            self.posts.lock().unwrap().push(SeenPost {
                url: url.to_string(),
                headers: headers.clone(),
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            Ok(HttpResponse {
                status: self.status,
                body: self.body.clone(),
                headers: Vec::new(),
            })
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            Err(NetError::Request("unused".into()))
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, NetError> {
            Err(NetError::Request("unused".into()))
        }
    }

    fn ctx_with(client: std::sync::Arc<FakeBigo>, cookie: &str) -> AdapterCtx {
        let mut cfg = vigilrec_config::Config::default();
        if !cookie.is_empty() {
            cfg.platforms_cfg.insert(
                "bigo".into(),
                vigilrec_config::PlatformConfig {
                    cookie: cookie.into(),
                    ..Default::default()
                },
            );
        }
        AdapterCtx::bare(
            client as std::sync::Arc<dyn vigilrec_net::HttpClient>,
            std::sync::Arc::new(cfg),
            "bigo",
        )
    }

    fn room(url: &str) -> RoomRef<'_> {
        RoomRef {
            platform: "bigo",
            url,
            name: "",
        }
    }

    const LIVE: &str = r#"{"code":0,"data":{"alive":1,"nick_name":"Alice","roomTopic":"Hello","hls_src":"https://cdn.bigo.tv/live/a.m3u8","cdn_src":["https://cdn2.bigo.tv/live/a.m3u8"],"avatar":"https://img/a.jpg","needLogin":false}}"#;

    #[test]
    fn site_id_forms() {
        assert_eq!(parse_site_id("https://www.bigo.tv/12345").unwrap(), "12345");
        assert_eq!(
            parse_site_id("https://www.bigo.tv/12345?from=web").unwrap(),
            "12345"
        );
        assert_eq!(
            parse_site_id("https://www.bigo.tv/abc?cid=1&h=778899").unwrap(),
            "778899"
        );
        assert_eq!(parse_site_id("778899").unwrap(), "778899");
        assert!(parse_site_id("https://evil.example/12345").is_err());
        assert!(parse_site_id("bad id").is_err());
    }

    #[test]
    fn matches_only_bigo_hosts() {
        let b = Bigo;
        assert!(b.matches("https://www.bigo.tv/123"));
        assert!(b.matches("https://bigo.tv/123"));
        assert!(b.matches("https://live.bigo.tv/123"));
        assert!(!b.matches("https://notbigo.tv/123"));
        assert!(!b.matches("https://example.com/123"));
    }

    #[test]
    fn cookie_forms() {
        assert_eq!(
            cookie_header("uniqid-abc"),
            Some("uniqid=uniqid-abc".into())
        );
        assert_eq!(cookie_header("uniqid=abc"), Some("uniqid=abc".into()));
        assert_eq!(
            cookie_header("Cookie: uniqid=abc"),
            Some("uniqid=abc".into())
        );
        assert_eq!(
            cookie_header(r#"{"uniqid":"abc"}"#),
            Some("uniqid=abc".into())
        );
        assert_eq!(
            cookie_header("_ga=1; uniqid=abc; tid=xyz; deviceId=web_1"),
            Some("uniqid=abc".into())
        );
        assert_eq!(cookie_header("_ga=1; tid=xyz"), None);
        assert_eq!(cookie_header("   "), None);
    }

    #[tokio::test]
    async fn probe_404_is_unknown_not_offline_or_gone() {
        // docs/04 §4：BIGO 的 404 没有权威「房间不存在」语义，必须落 unknown，
        // 不能误判离线、也不能判删号（否则一次抽风就永久摘房）。
        let client = std::sync::Arc::new(FakeBigo::new(404, ""));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/12345"))
            .await
            .unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[tokio::test]
    async fn probe_live_parses_fields_and_sends_reference_form() {
        let client = std::sync::Arc::new(FakeBigo::new(200, LIVE));
        let ctx = ctx_with(client.clone(), "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/12345"))
            .await
            .unwrap();
        assert!(p.live());
        assert_eq!(p.status, LiveStatus::Public);
        assert_eq!(p.streamer, "Alice");
        assert_eq!(p.title, "Hello");
        assert_eq!(p.cover.as_deref(), Some("https://img/a.jpg"));

        let posts = client.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].url,
            "https://ta.bigo.tv/official_website/studio/getInternalStudioInfo"
        );
        assert_eq!(
            posts[0].body,
            "siteId=12345&verify=&token=&isEncrypt=0&supportHevc=0"
        );
        let hdr = &posts[0].headers;
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type")
                && v == "application/x-www-form-urlencoded;charset=UTF-8"));
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("referer") && v == "https://www.bigo.tv/12345"));
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("origin") && v == "https://www.bigo.tv"));
        assert!(hdr
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("user-agent")));
        assert!(hdr
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept-language")));
    }

    #[tokio::test]
    async fn probe_offline_returns_offline_probe() {
        let body = r#"{"code":0,"data":{"alive":0,"nick_name":"Bob"}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert!(!p.live());
        assert_eq!(p.status, LiveStatus::Offline);
        assert_eq!(p.streamer, "Bob");
    }

    #[tokio::test]
    async fn need_login_without_cookie_is_auth_required_status() {
        let body = r#"{"code":0,"data":{"alive":1,"needLogin":true}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert_eq!(p.status, LiveStatus::AuthRequired);
        assert_eq!(p.raw_status.as_deref(), Some("needLogin=1"));
    }

    #[tokio::test]
    async fn offline_need_login_with_cookie_is_offline_not_auth() {
        let body = r#"{"code":0,"data":{"alive":0,"nick_name":"Bob","needLogin":true}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert!(!p.live());
        assert_eq!(p.status, LiveStatus::Offline);
    }

    #[tokio::test]
    async fn need_login_uses_presence_for_alive_uid_and_room_id() {
        let post = r#"{"code":0,"data":{"alive":0,"needLogin":true,"hls_src":"https://cdn.bigo.tv/live/a.m3u8"}}"#;
        let presence = r#"{"code":0,"data":{"alive":1,"uid":42,"roomId":"room-42","nickname":"PresenceName","roomTopic":"晚安","ogImage":"https://img/p.jpg"}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, post).with_get(presence));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert!(p.live());
        assert_eq!(p.streamer, "PresenceName");
        assert_eq!(p.title, "晚安");
        assert_eq!(p.cover.as_deref(), Some("https://img/p.jpg"));
        let opaque = p.opaque.expect("opaque").0;
        assert_eq!(opaque["room_id"], "room-42");
        assert_eq!(opaque["uid"], 42);
    }

    /// 回归：带「有效但 studio 降级」的 Cookie（needLogin=false、alive=0、roomId=0），
    /// presence 仍报 alive=1 且 aliOSUrl 里带真实频道号——必须判在线并补到 roomId。
    /// 这正是前端「在播却显示离线 + 录不了」的根因。
    #[tokio::test]
    async fn degraded_cookie_offline_studio_uses_presence_app_link_for_room_id() {
        // studio：身份过了（needLogin=false）但把 alive/roomId 都置 0、无地址。
        let post = r#"{"code":0,"data":{"alive":0,"needLogin":false,"uid":907876988,"roomId":0}}"#;
        // presence：真在播，频道号在 aliOSUrl 里（uid 与 studio 一致）。
        let presence = r#"{"code":0,"data":{"alive":1,"uid":907876988,"roomStatus":6,"nickname":"仙仙古筝","roomTopic":"静心","aliOSUrl":"bigolive://livevideoshow?roomid=7683349247356100191&uid=907876988&visitor=1"}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, post).with_get(presence));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1137664074"))
            .await
            .unwrap();
        assert!(p.live(), "降级 cookie 下应判在线");
        assert_eq!(p.status, LiveStatus::Public);
        assert_eq!(p.streamer, "仙仙古筝");
        assert_eq!(p.title, "静心");
        let opaque = p.opaque.expect("opaque").0;
        // 关键：roomId 从 app link 补出来，才能继续走原生 pJoin。
        assert_eq!(opaque["room_id"], "7683349247356100191");
        assert_eq!(opaque["uid"], 907876988u64);
    }

    /// app link 里 uid 与主播 uid 不符时，不能采信其 roomid（防止拿到别间房频道）。
    #[test]
    fn room_from_app_link_rejects_uid_mismatch() {
        let link = "bigolive://livevideoshow?roomid=7683349247356100191&uid=111&visitor=1";
        assert_eq!(room_from_app_link(link, 907876988), None);
        assert_eq!(
            room_from_app_link(link, 111).as_deref(),
            Some("7683349247356100191")
        );
        // 非 bigolive scheme / roomid=0 / 空 uid 都要拒绝。
        assert_eq!(room_from_app_link("https://x/y?roomid=1&uid=1", 1), None);
        assert_eq!(
            room_from_app_link("bigolive://livevideoshow?roomid=0&uid=1", 1),
            None
        );
        assert_eq!(
            room_from_app_link("bigolive://livevideoshow?roomid=5&uid=1", 0),
            None
        );
    }

    /// needLogin 的离线房间：studio 把昵称/头像清空，presence 仍能给出真实
    /// 主播名与封面，不能再退化成纯房间号。
    #[tokio::test]
    async fn offline_need_login_uses_presence_name_and_cover() {
        let post = r#"{"code":0,"data":{"alive":0,"needLogin":true,"uid":890406569}}"#;
        let presence = r#"{"code":0,"data":{"uid":890406569,"nickname":"雪夜 ❄️","roomTopic":"晚安","alive":0,"ogImage":"https://img/p.jpg"}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, post).with_get(presence));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1120573490"))
            .await
            .unwrap();
        assert!(!p.live());
        assert_eq!(p.status, LiveStatus::Offline);
        assert_eq!(p.streamer, "雪夜 ❄️");
        assert_eq!(p.title, "晚安");
        assert_eq!(p.cover.as_deref(), Some("https://img/p.jpg"));
    }

    #[tokio::test]
    async fn nonzero_code_is_unknown_status() {
        let body = r#"{"code":1001,"data":{}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .expect("业务码异常应落 unknown 状态而不是探测错误");
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[tokio::test]
    async fn resolve_uses_hls_with_reference_headers() {
        let client = std::sync::Arc::new(FakeBigo::new(200, LIVE));
        let ctx = ctx_with(client.clone(), "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/12345"))
            .await
            .unwrap();
        let plan = Bigo.resolve(&ctx, &p).await.unwrap();
        let StreamPlan::Hls(h) = plan else {
            panic!("必须产出 HLS");
        };
        assert_eq!(h.url, "https://cdn.bigo.tv/live/a.m3u8");
        assert_eq!(
            h.alternates,
            vec!["https://cdn2.bigo.tv/live/a.m3u8".to_string()]
        );
        assert_eq!(h.proxy, ProxyLeg::Cdn);
        assert_eq!(h.variant, VariantPolicy::HighestBitrate);
        assert!(h.keys.mouflon.is_none());
        assert!(h.keys.decoder.is_none());
        assert!(h
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("referer") && v == "https://www.bigo.tv/12345"));
        assert!(h
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("origin") && v == "https://www.bigo.tv"));
        assert!(
            !h.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie")),
            "媒体 CDN 不能携带账号 Cookie"
        );
        // resolve 直接用 probe 里的地址，不再打 API。
        assert_eq!(client.posts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resolve_falls_back_to_cdn_src() {
        let body = r#"{"code":0,"data":{"alive":1,"nick_name":"A","hls_src":"","cdn_src":["not-a-url","https://cdn.bigo.tv/b/index.m3u8"],"needLogin":false}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        let plan = Bigo.resolve(&ctx, &p).await.unwrap();
        let StreamPlan::Hls(h) = plan else {
            panic!("必须产出 HLS");
        };
        assert_eq!(h.url, "https://cdn.bigo.tv/b/index.m3u8");
    }

    #[tokio::test]
    async fn null_data_is_unknown_status() {
        let body = r#"{"code":0,"data":null}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .expect("缺少 data 应落 unknown 状态");
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[tokio::test]
    async fn alive_without_playback_url_is_unknown_status() {
        let body = r#"{"code":0,"data":{"alive":1,"nick_name":"A"}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, body));
        let ctx = ctx_with(client, "");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .expect("在线但无地址应落 unknown 状态");
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }

    #[test]
    fn native_ready_needs_ticket_audio_and_video_routes() {
        let proxy = vigilrec_bigo::MediaProxy {
            ip: 0x7f00_0001,
            tcp: vec![443],
            udp: Vec::new(),
        };
        let mut channel = PJoinChannelRes {
            cookie: b"ticket".to_vec(),
            ..Default::default()
        };
        assert!(!native_ready(&channel), "缺少音频代理不能原生");
        channel.media = vec![proxy.clone()];
        assert!(!native_ready(&channel), "缺少视频代理不能原生");
        channel.video = vec![proxy];
        assert!(native_ready(&channel));
        channel.cookie.clear();
        assert!(!native_ready(&channel), "缺少票据不能原生");
    }

    #[test]
    fn guest_ready_needs_ticket_and_audio_routes_only() {
        let proxy = vigilrec_bigo::MediaProxy {
            ip: 0x7f00_0001,
            tcp: vec![443],
            udp: Vec::new(),
        };
        let mut channel = PJoinChannelRes {
            cookie: b"ticket".to_vec(),
            ..Default::default()
        };
        assert!(!guest_ready(&channel), "缺少音频代理不能分轨");
        channel.media = vec![proxy.clone()];
        // 语音多嘉宾本来就没有视频代理，`video` 为空不能否决分轨。
        assert!(guest_ready(&channel));
        // 混合多嘉宾即使有视频代理也照常通过。
        channel.video = vec![proxy];
        assert!(guest_ready(&channel));
        channel.cookie.clear();
        assert!(!guest_ready(&channel), "缺少票据不能分轨");
        channel.cookie = vec![b'x'; 65536];
        assert!(!guest_ready(&channel), "票据超过 64KB 不能分轨");
    }

    #[test]
    fn playback_candidates_prefer_pjoin_hls_and_dedupe() {
        let cdn = vec!["https://cdn.example/c.m3u8".to_string()];
        let got = playback_candidates(
            Some("https://cdn.example/native.m3u8"),
            &Some("https://cdn.example/web.m3u8".into()),
            &cdn,
        );
        assert_eq!(got[0], "https://cdn.example/native.m3u8");
        assert!(got.contains(&"https://cdn.example/web.m3u8".to_string()));
        assert!(got.contains(&"https://cdn.example/c.m3u8".to_string()));
        assert_eq!(got.len(), 3);
        // 空 extra 时退化为探测结果。
        assert_eq!(
            playback_candidates(None, &Some("https://cdn.example/web.m3u8".into()), &[]),
            vec!["https://cdn.example/web.m3u8".to_string()]
        );
    }

    #[test]
    fn messaging_ticket_decodes_uid_token_with_version_suffix() {
        // base64("abc") = YWJj
        assert_eq!(decode_uid_token("YWJj###VER2"), Some(b"abc".to_vec()));
        assert_eq!(decode_uid_token("  "), None);
        assert_eq!(decode_uid_token("!!!"), None);
    }

    #[test]
    fn studio_payload_accepts_numeric_and_string_ids() {
        for body in [
            r#"{"uid":123,"roomId":456}"#,
            r#"{"uid":"123","roomId":"456"}"#,
        ] {
            let data: StudioData = serde_json::from_str(body).unwrap();
            assert_eq!(data.uid, Some(123), "{body}");
            assert_eq!(data.room_id.as_deref(), Some("456"), "{body}");
        }
        let data: StudioData = serde_json::from_str(r#"{"roomId":null}"#).unwrap();
        assert!(data.room_id.is_none());
    }

    const ROOM_LIST: &str = r#"{"code":0,"data":{"resCode":"0","data":[
        {"bigo_id":"100","nick_name":"Alice","room_topic":"t1","user_count":5,
         "cover_m":"https://img/m.jpg","cover_l":"https://img/l.jpg","data1":"https://img/d.jpg","is_locked":0},
        {"bigo_id":"100","nick_name":"Alice2","room_topic":"dup","user_count":9,
         "cover_m":"","cover_l":"https://img/l2.jpg","data1":"","is_locked":0},
        {"bigo_id":"200","nick_name":"Bob","room_topic":"t2","user_count":7,
         "cover_m":"","cover_l":"https://img/l3.jpg","data1":"https://img/d2.jpg","is_locked":1},
        {"bigo_id":"","nick_name":"empty"},
        {"bigo_id":"abc","nick_name":"bad"},
        {"bigo_id":"300","nick_name":"Carol","room_topic":"t3","user_count":1}
    ]}}"#;

    #[tokio::test]
    async fn list_rooms_parses_maps_and_dedups() {
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(ROOM_LIST));
        let ctx = ctx_with(client.clone(), "");
        let rooms = Bigo::list_rooms(&ctx, "ALL").await.unwrap();
        assert_eq!(rooms.len(), 3);
        assert_eq!(rooms[0].room_id, 100);
        assert_eq!(rooms[0].name, "Alice");
        assert_eq!(rooms[0].title, "t1");
        assert_eq!(rooms[0].cover, "https://img/m.jpg");
        assert_eq!(rooms[0].viewers, 5);
        assert!(rooms[0].online);
        assert!(!rooms[0].locked);
        // 重复 id 保留第一条；cover_m 空时回退 data1。
        assert_eq!(rooms[1].room_id, 200);
        assert_eq!(rooms[1].cover, "https://img/d2.jpg");
        assert!(rooms[1].locked);
        // 无任何封面时给空串，不报错。
        assert_eq!(rooms[2].room_id, 300);
        assert_eq!(rooms[2].cover, "");

        let gets = client.gets.lock().unwrap();
        assert_eq!(gets.len(), 1);
        assert_eq!(
            gets[0].url,
            "https://ta.bigo.tv/official_website/OInterfaceWeb/vedioList/5?tabType=ALL&fetchNum=100"
        );
        let hdr = &gets[0].headers;
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("referer") && v == "https://www.bigo.tv/"));
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("origin") && v == "https://www.bigo.tv"));
        assert!(hdr
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("accept")
                && v == "application/json, text/plain, */*"));
        assert!(hdr
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("user-agent")));
        assert!(hdr.iter().any(|(k, _)| k.eq_ignore_ascii_case("sec-ch-ua")));
        assert!(hdr
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-site")));
    }

    #[test]
    fn room_tabs_include_hk_tw_vn() {
        for code in ["HK", "TW", "VN"] {
            assert!(bigo_room_tab_codes().any(|c| c == code), "缺少地区 {code}");
        }
    }

    #[test]
    fn parses_dynamic_region_groups_with_fallback_labels() {
        let body = br#"{
            "code": 0,
            "data": {"tabs": [
                {"id": "AS", "title": "Asia", "subTabs": [
                    {"id": "IN", "title": "India", "subTabs": []},
                    {"id": "ZZ", "title": "Newland", "subTabs": []}
                ]},
                {"id": "EU", "title": "Europe", "subTabs": [
                    {"id": "DE", "title": "Germany", "subTabs": []}
                ]}
            ]}
        }"#;
        let groups = parse_region_groups(body).unwrap();
        // 固定在最前补「全部地区（ALL）」，与旧静态表默认行为一致。
        assert_eq!(groups[0].id, "ALL");
        assert_eq!(groups[0].regions[0].code, "ALL");
        assert_eq!(groups[1].id, "AS");
        assert_eq!(groups[1].label, "亚洲", "已知大洲用中文名");
        assert_eq!(groups[1].regions[0].label, "印度", "已知地区用中文名");
        assert_eq!(
            groups[1].regions[1].label, "Newland",
            "上游新增地区直接采用 title"
        );
        assert_eq!(groups[1].regions[1].code, "ZZ");
    }

    #[tokio::test]
    async fn list_rooms_rejects_unknown_tab_without_request() {
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get("{}"));
        let ctx = ctx_with(client.clone(), "");
        let err = Bigo::list_rooms(&ctx, "XX").await.unwrap_err();
        assert!(matches!(err, SourceError::Unsupported(_)), "{err:?}");
        assert!(client.gets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_rooms_nonzero_rescode_is_upstream() {
        let body = r#"{"code":0,"data":{"resCode":"1001","data":[]}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(body));
        let ctx = ctx_with(client, "");
        // 用不与其它用例共享的 tab：`list_rooms` 走统一 ListCache，同一 key
        // 的成功结果会缓存 60s，复用 "ALL" 会让「期望报错」的用例读到缓存。
        let err = Bigo::list_rooms(&ctx, "HK").await.unwrap_err();
        assert!(matches!(err, SourceError::Upstream(_)), "{err:?}");
        assert!(err.to_string().contains("1001"));
    }

    #[test]
    fn retry_after_parses_seconds_and_falls_back() {
        let short = vigilrec_net::HttpResponse {
            status: 429,
            body: Vec::new(),
            headers: vec![("Retry-After".into(), "7".into())],
        };
        // 平台给的时长低于 30s 时抬到冷却下限（对齐参考实现 max(delay, 30s)）。
        assert_eq!(retry_after(&short), Duration::from_secs(30));
        let long = vigilrec_net::HttpResponse {
            status: 429,
            body: Vec::new(),
            headers: vec![("Retry-After".into(), "120".into())],
        };
        assert_eq!(retry_after(&long), Duration::from_secs(120));
        let no_header = vigilrec_net::HttpResponse {
            status: 429,
            body: Vec::new(),
            headers: Vec::new(),
        };
        assert_eq!(retry_after(&no_header), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn rate_limit_is_reported_as_status() {
        let client = std::sync::Arc::new(FakeBigo::new(429, ""));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert_eq!(p.status, LiveStatus::RateLimited);
    }

    /// 403 与 429 同处理：BIGO 边缘用 403 表达风控/限流
    /// （`refs/bigo-live-recorder/internal/bigo/client.go:341-349`）。
    #[tokio::test]
    async fn forbidden_is_treated_as_rate_limit() {
        let client = std::sync::Arc::new(FakeBigo::new(403, ""));
        let ctx = ctx_with(client, "uniqid-abc");
        let p = Bigo
            .probe(&ctx, &room("https://www.bigo.tv/1"))
            .await
            .unwrap();
        assert_eq!(p.status, LiveStatus::RateLimited);
    }

    #[tokio::test]
    async fn list_rooms_empty_region_is_empty_list() {
        let body = r#"{"code":0,"data":{"resCode":"1","data":null}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(body));
        let ctx = ctx_with(client, "");
        let rooms = Bigo::list_rooms(&ctx, "MO").await.unwrap();
        assert!(rooms.is_empty());
    }

    /// 部分地区字段整条给 `null`：不能因为一个 null 让整个列表解析失败。
    #[tokio::test]
    async fn list_rooms_tolerates_null_fields() {
        let body = r#"{"code":0,"data":{"resCode":"0","data":[
            {"bigo_id":"100","nick_name":null,"room_topic":null,"user_count":null,
             "cover_m":null,"cover_l":null,"data1":null,"is_locked":null},
            {"bigo_id":"200","nick_name":"Bob","room_topic":"t","user_count":"7",
             "cover_m":"https://img/c.jpg"}
        ]}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(body));
        let ctx = ctx_with(client, "");
        let rooms = Bigo::list_rooms(&ctx, "TH").await.unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].room_id, 100);
        assert_eq!(rooms[0].name, "");
        assert_eq!(rooms[0].cover, "");
        assert_eq!(rooms[1].viewers, 7);
        assert_eq!(rooms[1].cover, "https://img/c.jpg");
    }

    #[tokio::test]
    async fn list_rooms_non_array_data_is_upstream() {
        let body = r#"{"code":0,"data":{"resCode":"0","data":null}}"#;
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(body));
        let ctx = ctx_with(client, "");
        let err = Bigo::list_rooms(&ctx, "TW").await.unwrap_err();
        assert!(matches!(err, SourceError::Upstream(_)), "{err:?}");
    }

    #[tokio::test]
    async fn list_rooms_caps_at_fetch_num() {
        let items: Vec<String> = (1..=120)
            .map(|i| format!(r#"{{"bigo_id":"{i}","nick_name":"n{i}"}}"#))
            .collect();
        let body = format!(
            r#"{{"code":0,"data":{{"resCode":"0","data":[{}]}}}}"#,
            items.join(",")
        );
        let client = std::sync::Arc::new(FakeBigo::new(200, "").with_get(body));
        let ctx = ctx_with(client, "");
        let rooms = Bigo::list_rooms(&ctx, "JP").await.unwrap();
        assert_eq!(rooms.len(), BIGO_ROOM_FETCH_NUM);
        assert_eq!(rooms[0].room_id, 1);
        assert_eq!(
            rooms[BIGO_ROOM_FETCH_NUM - 1].room_id,
            BIGO_ROOM_FETCH_NUM as u64
        );
    }
}
