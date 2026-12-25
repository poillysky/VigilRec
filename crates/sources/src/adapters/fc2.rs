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

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, VariantPolicy,
};

/// FC2 适配器。
pub struct Fc2;

/// 站点内置根域：配置 `host` 为空时回落本值。
pub const HOST_DEFAULT: &str = "https://live.fc2.com";

/// 当前生效的接口域名：配置了 `platforms_cfg.fc2.host` 用配置值（去尾斜杠），
/// 未配置时回落内置 [`HOST_DEFAULT`]。
pub(crate) fn host_for(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 对齐 fc2-live-dl-go `api_client.go`：`2.2.1` 与 `[1]` 之间是**两个空格**。
pub(crate) const CLIENT_VERSION: &str = "2.2.1  [1]";

/// `getControlServer` 的表单体（`mode=play` → 请求推送清单）。
/// 抽出来给适配器本体与长连接守护 [`super::fc2_ws_keepalive`] 共用，避免两处漂移。
pub(crate) fn control_form(channel_id: &str, version: &str, orz: &str) -> Vec<u8> {
    form_encode(&[
        ("channel_id", channel_id),
        ("mode", "play"),
        ("orz", orz),
        ("channel_version", version),
        ("client_version", CLIENT_VERSION),
        ("client_type", "pc"),
        ("client_app", "browser_hls"),
        ("ipv6", ""),
    ])
}

/// 由 `getControlServer` 返回的 `url` + `control_token` 拼出 control WS 地址。
/// 返回 `None` 表示 `url` 为空。
pub(crate) fn build_control_ws_url(url: &str, control_token: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let token = vigilrec_net::percent_encode(control_token);
    let sep = if url.contains('?') { '&' } else { '?' };
    Some(format!("{url}{sep}control_token={token}"))
}

/// 从发起到拿到清单的总预算（参考实现 5s×5 次重试；这里一次连接即够）。
const WS_TIMEOUT: Duration = Duration::from_secs(15);

/// 心跳/响应等待上限（单条消息）。
const WS_MSG_TIMEOUT: Duration = Duration::from_secs(10);

/// 从 URL（或裸频道号）提取 FC2 channel id。
///
/// 支持 `https://live.fc2.com/{id}/`、`https://live.fc2.com/adult/{id}/` 与纯数字。
pub(crate) fn channel_id(url: &str) -> Option<String> {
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
/// 共享件见 [`vigilrec_net::form_encode`]（C6）。
fn form_encode(params: &[(&str, &str)]) -> Vec<u8> {
    vigilrec_net::form_encode(params)
}

/// 请求头：referer/origin + 可选登录 Cookie（FC2 成人内容需登录态）。
fn fc2_headers(ctx: &AdapterCtx) -> Vec<(String, String)> {
    let host = host_for(ctx);
    let mut h = vec![
        ("referer".into(), format!("{host}/")),
        ("origin".into(), host),
        (
            "accept".into(),
            "application/json, text/javascript, */*; q=0.01".into(),
        ),
    ];
    let cookie = effective_cookie(ctx);
    if !cookie.is_empty() {
        h.push(("cookie".into(), cookie));
    }
    h
}

// ---- Cookie 续期 -------------------------------------------------------
//
// 对齐 `refs/fc2-live-dl-go`：FC2 登录有验证码，**不能用账号密码登录**，
// 只能用现有 Cookie 访问一次 `live.fc2.com/login/` 让服务端续期会话，
// 把响应里的 `Set-Cookie` 合并回来。参考实现每 24h 做一次；我们在探测到
// 在线时按同一周期触发，并在 WS 回 4507 时立即补做一次。

/// 续期周期：24h（对齐参考 `cookiesRefreshDuration: 24h`）。
const SESSION_REFRESH_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// 进程内最新 Cookie（config 值 → 续期后覆盖）。重启后回到 config 值。
static SESSION_COOKIE: OnceLock<Mutex<Option<(String, i64, String)>>> = OnceLock::new();
/// 最近一次续期**尝试**时间，避免失败时每轮探测都打登录页。
static LAST_REFRESH_AT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// 最近一次**登录有效性**判定：`0=未检查`、`1=有效`、`-1=无效`。
///
/// 只在配了 Cookie 且做过续期检查时才可能为 `-1`（游客态不会走到这里）。
/// 用途是让 probe **提前**发现「Cookie 已失效」，而不是等 control WS 回 4507
/// 或分片 403 才被动暴露。
static SESSION_VALID: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(0);

/// 判定首页是否处于**未登录**态（游客页会出现指向 SSO 的登录表单）。
///
/// 判据取**登录表单 action**（`id.fc2.com/login`）：只有未登录页面才渲染它。
/// **不能用 `logout` 反向判断**——实测有效 Cookie、能正常拉流的房间里，首页也
/// 可能不含 `logout`（新版页面走 UA 分流下发 SPA 骨架），会把好 Cookie 误报成
/// 「已失效」。反过来，骨架页两项都没有时判**已登录**（保守：宁可晚发现，也不
/// 冤枉一个能用的 Cookie）。
fn is_logged_in(body: &str) -> bool {
    !body.contains("id.fc2.com/login")
}

/// 探一次登录态（`GET {HOST}/` 看是否含 `logout`）。
///
/// `None` = 网络/上游异常，**无法判定**：此时保持既有结论不变，绝不能因为一次
/// 请求失败就宣称「Cookie 失效」（会把网络抖动变成登录告警）。
async fn check_login(ctx: &AdapterCtx) -> Option<bool> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = fc2_headers(ctx);
    headers.push((
        "accept".into(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
    ));
    let resp = http
        .get(&format!("{}/", host_for(ctx)), &headers)
        .await
        .ok()?;
    if !resp.is_success() {
        return None;
    }
    Some(is_logged_in(&String::from_utf8_lossy(&resp.body)))
}

/// 全局串行锁：FC2 同一 Cookie 的 control WS 会话**有并发上限**（实测并发开两个
/// control WS 后，服务端给后来者的 token 是「陪跑死 token」——master_playlist 仍返
/// 200，但其下发的子清单/分片 token 不续签、GET 一律 403）。probe / resolve /
/// stream_missing 会并发调 [`fetch_playlist`]，必须保证同一时刻只开一个 control WS
/// 会话，否则拿到的清单 token 是死的、录制子清单 403。此锁把「getControlServer POST
/// + 连 WS + 收 get_hls_information」整段串行化。
static WS_SERIAL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

/// 获取全局 WS 串行锁。
async fn ws_serial_guard() -> tokio::sync::MutexGuard<'static, ()> {
    WS_SERIAL
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

/// 当前生效的 Cookie：优先进程内续期结果，否则配置值。
///
/// 第三项是这份续期结果所派生的**配置 cookie**（seed）：用户改了
/// `config.yml` 的 cookie 后，旧续期结果必须自动失效，否则永远压过新配置。
pub(crate) fn effective_cookie(ctx: &AdapterCtx) -> String {
    let cfg_cookie = ctx
        .platform_cfg()
        .map(|c| c.cookie.trim().to_string())
        .unwrap_or_default();
    if let Some((cookie, _, seed)) = SESSION_COOKIE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
    {
        if !cookie.is_empty() && seed == cfg_cookie {
            return cookie;
        }
    }
    cfg_cookie
}

/// 把 `Set-Cookie` 合并进现有 Cookie 串，返回（新串, 是否有变化）。
fn merge_set_cookie(existing: &str, headers: &[(String, String)]) -> (String, bool) {
    let mut pairs: Vec<(String, String)> = existing
        .split(';')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    let mut changed = false;
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let Some((k, v)) = value.split(';').next().and_then(|p| p.split_once('=')) else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() {
            continue;
        }
        // 会话身份 cookie 不能被**游客态**的登录页响应覆盖：`GET /login/` 会
        // 对未识别会话回 307 并下发一个全新的 PHPSESSID（游客态），合并进正在
        // 用的登录会话会把它毒化成游客 → 之后分片（media-worker 严格校验登录）
        // 一律 403。master/子清单层宽松不校验，所以只有分片炸，极具迷惑性。
        // 已有 PHPSESSID 时永不覆盖；缺失时（首次）才接受服务端下发的。
        if k.eq_ignore_ascii_case("PHPSESSID")
            && pairs
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("PHPSESSID"))
        {
            continue;
        }
        match pairs.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(k)) {
            Some(slot) if slot.1 != v => {
                slot.1 = v.to_string();
                changed = true;
            }
            Some(_) => {}
            None => {
                pairs.push((k.to_string(), v.to_string()));
                changed = true;
            }
        }
    }
    let merged = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    (merged, changed)
}

/// 用现有 Cookie 走一次登录入口续期。成功（拿到任意 2xx/3xx 页面）即算完成。
async fn refresh_session(ctx: &AdapterCtx) -> bool {
    if effective_cookie(ctx).is_empty() {
        return false;
    }
    LAST_REFRESH_AT.store(vigilrec_net::now_ms(), std::sync::atomic::Ordering::Relaxed);
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = fc2_headers(ctx);
    headers.push((
        "accept".into(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
    ));
    let login_url = format!("{}/login/", host_for(ctx));
    match http.get(&login_url, &headers).await {
        Ok(resp) => {
            let (cookie, changed) = merge_set_cookie(&effective_cookie(ctx), &resp.headers);
            if changed {
                let seed = ctx
                    .platform_cfg()
                    .map(|c| c.cookie.trim().to_string())
                    .unwrap_or_default();
                if let Ok(mut slot) = SESSION_COOKIE.get_or_init(|| Mutex::new(None)).lock() {
                    *slot = Some((cookie, vigilrec_net::now_ms(), seed));
                }
                tracing::info!("FC2 Cookie 已续期（Set-Cookie 已合并）");
            }
            // 续期完顺手验一次登录态：`logout` 不在首页 = Cookie 已失效。
            // 只在「状态翻转」时告警，避免每 24h 都刷一条同样的话。
            if let Some(ok) = check_login(ctx).await {
                let next: i8 = if ok { 1 } else { -1 };
                let prev = SESSION_VALID.swap(next, std::sync::atomic::Ordering::Relaxed);
                if !ok && prev != -1 {
                    tracing::warn!(
                        "FC2 Cookie 已失效（首页出现 SSO 登录表单），请在 config.yml 更新 cookie"
                    );
                }
            }
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "FC2 Cookie 续期请求失败");
            false
        }
    }
}

/// 24h 周期续期（只在在线探测时调用，避免离线房间白打登录页）。
async fn maybe_refresh_session(ctx: &AdapterCtx) {
    let now = vigilrec_net::now_ms();
    let last = LAST_REFRESH_AT.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) >= SESSION_REFRESH_TTL_MS {
        refresh_session(ctx).await;
    }
}

/// 从 Cookie 串里取 `l_ortkn`（getControlServer 的 `orz` 参数；无则空串）。
/// 共享件见 [`vigilrec_net::cookie::field`]（C10）。
pub(crate) fn orz_from_cookie(ctx: &AdapterCtx) -> String {
    let cookie = effective_cookie(ctx);
    vigilrec_net::cookie::field(&cookie, "l_ortkn").unwrap_or_default()
}

/// JSON 数字宽容解析：FC2 部分字段有时是 `1`、有时是 `"1"`。
/// 共享件见 [`crate::jsonx::as_i64`]（C7），取不到按 0。
fn loose_i64(v: &serde_json::Value) -> i64 {
    crate::jsonx::as_i64(Some(v)).unwrap_or(0)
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
    /// 有料番組（按分钟/场次扣点）。
    #[serde(default)]
    fee: serde_json::Value,
    /// 门票番組（需单独购票）。
    #[serde(default)]
    ticket_only: serde_json::Value,
    #[serde(default)]
    ticket_price: serde_json::Value,
    /// 登录限制标志：`>0` 表示「需登录才能观看」（会员/积分直播等）。
    /// 这类房间未授权时 control WS 会直接回 4508，不该当公开房去拉流。
    #[serde(default)]
    login_only: serde_json::Value,
    /// 会员专享标志（部分房）。与 `login_only` 同属受限番組。
    #[serde(default)]
    is_premium: serde_json::Value,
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
pub(crate) struct HlsInfo {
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

/// mode → 画质档位（对齐 fc2-live-dl-go `QualityFromMode`：`(mode/10)*10`，
/// 90=纯音频）。
fn quality_of(mode: i64) -> i64 {
    if mode >= 90 {
        90
    } else {
        (mode / 10) * 10
    }
}

/// 解析配置里的目标画质：`150Kbps`/`400Kbps`/`1.2Mbps`/`2Mbps`/`3Mbps`/`sound`，
/// 也接受裸数字（10..=50、90）。
fn parse_quality_target(raw: &str) -> Option<i64> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "150kbps" => Some(10),
        "400kbps" => Some(20),
        "1.2mbps" => Some(30),
        "2mbps" => Some(40),
        "3mbps" => Some(50),
        "sound" => Some(90),
        other => other.parse::<i64>().ok().map(quality_of),
    }
}

/// 三组清单合并后按目标档选：精确命中优先；否则先降档（参考
/// `prefers_higher=false` 默认方向），再考虑升档；无目标时取最高档。
///
/// 返回 `(URL, 实际档位)`，调用方据此判断要不要等更高画质。
///
/// **注意 master_playlist 与 media playlist 的区别（FC2 新版结构）**：
/// WS 的 `get_hls_information` 会同时给出两类条目——
/// - `mode 0/1/2`（`/N/master_playlist?targets=..`）是 **master 清单**，本身
///   可 GET 200，返回 `#EXT-X-STREAM-INF` 多码率变体，**里面下发的新 token 才有
///   效**；
/// - `mode 20/30/40/90`（`/N/playlist?c=..&d=..`）是 **media 子清单直链**，其
///   token 是死的——直接 GET 一律 403。
///
/// 早先按 `mode_key` 取最高档会挑中 `mode 4x` 的 media 直链（403），导致
/// 「清单拉取失败 返回 403」死循环。正解是**一律以 master 清单为入口**：让
/// capture 侧走 `master → select_variant → media` 两级解析，子清单与分片才能
/// 带上 master 下发的新 token 正常下载。因此这里优先挑 master 条目。
/// 供长连接守护解析 `_response_`：把 `arguments` 解析成 `HlsInfo` 并挑出
/// master 清单 `(url, quality)`。失败/空返回 `None`（守护忽略该帧即可）。
pub(crate) fn parse_hls_response(args: &serde_json::Value) -> Option<(String, i64)> {
    let info: HlsInfo = serde_json::from_value(args.clone()).ok()?;
    pick_quality(&info, None)
}

fn pick_quality(info: &HlsInfo, target: Option<i64>) -> Option<(String, i64)> {
    let mut all: Vec<&Playlist> = info
        .playlists
        .iter()
        .chain(info.playlists_high_latency.iter())
        .chain(info.playlists_middle_latency.iter())
        .filter(|p| !p.url.trim().is_empty())
        .collect();

    // 1) 优先返回 master 清单条目（mode 0/1/2，或 path 含 master_playlist）。
    //    三组里各有一条 master（latency 不同），取 mode 最小者（0=标准延迟）。
    let master = all
        .iter()
        .filter(|p| p.url.contains("master_playlist") || p.mode <= 2)
        .min_by_key(|p| p.mode)
        .copied();
    if let Some(m) = master {
        // master 本身不锁档位，quality 报 0 表示「交给 capture 侧按 variant 选档」。
        // 目标画质由 HlsPlan.variant 决定（见 resolve 里映射）。
        let _ = target;
        return Some((m.url.trim().to_string(), 0));
    }

    // 2) 兜底：没有 master 条目时（旧结构/异常），退回原来的按档挑 media 直链逻辑。
    all.sort_by_key(|p| std::cmp::Reverse(mode_key(p.mode)));
    let pick = match target {
        None => all.first().copied(),
        Some(t) => all
            .iter()
            .find(|p| quality_of(p.mode) == t)
            .or_else(|| {
                all.iter()
                    .filter(|p| quality_of(p.mode) < t)
                    .max_by_key(|p| quality_of(p.mode))
            })
            .or_else(|| {
                all.iter()
                    .filter(|p| quality_of(p.mode) > t)
                    .min_by_key(|p| quality_of(p.mode))
            })
            .copied(),
    }?;
    Some((pick.url.trim().to_string(), quality_of(pick.mode)))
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
    let member_api = format!("{}/api/memberApi.php", host_for(ctx));
    let resp = http.post(&member_api, &headers, body).await?;
    if resp.status == 503 {
        return Err(SourceError::RateLimited {
            message: "fc2 memberApi 503".into(),
            retry_after: Some(Duration::from_secs(180)),
        });
    }
    // 404/410 **不是「下播」也不是「删号」**：FC2 没有权威的「房间不存在」字段
    // （docs/04 §4），按 unknown 交给编排层保留上次状态并重试，避免把一次上游
    // 抽风当成离线/终态。
    if resp.status == 404 || resp.status == 410 {
        return Err(SourceError::Unknown(format!(
            "fc2 memberApi HTTP {}",
            resp.status
        )));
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

/// 只取频道当前的 `version` 字段（`channel_version`，是每场流的随机 token，会变）。
///
/// `getControlServer.php` 的 `channel_version` 必须是这个**真实频道 version**，
/// 而不是客户端版本串（`CLIENT_VERSION`）。传错（如把 `"2.2.1  [1]"` 当
/// `channel_version`）会让 control WS 一握手就被 `control_disconnection 4501`
/// 踢下线——这正是守护 WS 连上即 4501 的根因。
///
/// 供 [`super::fc2_ws_keepalive`] 守护在每次建立 control WS 前调用。
pub(crate) async fn fetch_channel_version(
    http: &dyn vigilrec_net::HttpClient,
    cookie: &str,
    id: &str,
    host: &str,
) -> Option<String> {
    let mut headers = vec![
        ("referer".to_string(), format!("{host}/")),
        ("origin".to_string(), host.to_string()),
        (
            "accept".to_string(),
            "application/json, text/javascript, */*; q=0.01".to_string(),
        ),
        (
            "content-type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ),
    ];
    if !cookie.is_empty() {
        headers.push(("cookie".to_string(), cookie.to_string()));
    }
    let body = form_encode(&[
        ("channel", "1"),
        ("profile", "1"),
        ("user", "1"),
        ("streamid", id),
    ]);
    let member_api = format!("{host}/api/memberApi.php");
    let resp = http.post(&member_api, &headers, body).await.ok()?;
    if !resp.is_success() {
        return None;
    }
    let parsed: MemberApiResponse = serde_json::from_slice(&resp.body).ok()?;
    let ch = parsed.data?.channel_data?;
    let v = ch.version.trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// 是否付费/受限番組（有料 / 门票 / 需登录观看）。
/// `login_only>0` 涵盖会员/积分直播——未授权时 WS 回 4508，不能当公开房拉流。
fn is_paid(ch: &ChannelData) -> bool {
    loose_i64(&ch.fee) > 0
        || loose_i64(&ch.ticket_only) > 0
        || loose_i64(&ch.ticket_price) > 0
        || loose_i64(&ch.login_only) > 0
        || loose_i64(&ch.is_premium) > 0
}

/// 受限房子类：积分房 vs 门票房。
/// - 积分房（会员/按分钟扣点）：`login_only>0` / `is_premium>0`（FC2 的会员积分直播）。
/// - 门票房（单场买票）/ 有料番組：`ticket_only`/`ticket_price`/`fee`。
///
/// 两者都归 `LiveStatus::Ticket`，再靠 [`crate::types::ProbeFlags::POINT`] 区分显示。
fn is_point_room(ch: &ChannelData) -> bool {
    loose_i64(&ch.login_only) > 0 || loose_i64(&ch.is_premium) > 0
}

/// 停流判定缓存：`channel_id → (检查时间, 是否无流)`。
///
/// probe 每轮都查一次 control+WS 太贵；30s 内复用上次结论。博主恢复推流后
/// 最迟一个 TTL 周期内会翻回「在线」并重新开录。
const STALL_CHECK_TTL_MS: i64 = 30_000;
static STALL_CACHE: OnceLock<Mutex<HashMap<String, (i64, bool)>>> = OnceLock::new();

/// 在线且**实际无流**的判定（带 30s 缓存）。查不清时返回 `false`，绝不误标停流。
async fn stream_missing(ctx: &AdapterCtx, channel_id: &str, version: &str) -> bool {
    let now = vigilrec_net::now_ms();
    let cache = STALL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((at, verdict)) = cache.lock().ok().and_then(|m| m.get(channel_id).copied()) {
        if now.saturating_sub(at) < STALL_CHECK_TTL_MS {
            return verdict;
        }
    }
    let verdict = match fetch_playlist(ctx, channel_id, version, None, true).await {
        // 有清单 = 真的在播；`publish_stop`/空清单 = 在线但没流。
        Ok(PlaylistOutcome::Ready { .. }) => false,
        Ok(PlaylistOutcome::Empty | PlaylistOutcome::Stopped) => true,
        // 网络/协议错误无法判定：宁可显示在线，也不误报停流。
        Err(e) => {
            tracing::debug!(error = %e, "fc2 停流检查失败，保留在线");
            false
        }
    };
    if let Ok(mut m) = cache.lock() {
        m.insert(channel_id.to_string(), (now, verdict));
    }
    verdict
}

/// 一次清单拉取的结果。
enum PlaylistOutcome {
    /// 有可播清单：URL + 实际档位。
    Ready { url: String, quality: i64 },
    /// 平台回了 `_response_`，但清单为空（在线无流）。
    Empty,
    /// 平台明确 `publish_stop`（主播已停推，接口可能仍报在线）。
    Stopped,
}

/// 拉一次 HLS 清单（control + WS）。
///
/// `Err` = 网络/协议/鉴权失败（调用方决定是报错还是保留状态）。
///
/// **串行化**：FC2 同一 Cookie 的 control WS 会话有并发上限，并发开会拿到死 token
/// （见 [`WS_SERIAL`]）。这里的做法是——每次真正去做「getControlServer + WS」时持
/// [`WS_SERIAL`] 锁，遇 4507（登录失效）**先释放锁**、续期 Cookie，再重新加锁重试，
/// 避免在锁内递归造成自锁。
async fn fetch_playlist(
    ctx: &AdapterCtx,
    channel_id: &str,
    version: &str,
    target: Option<i64>,
    allow_refresh: bool,
) -> Result<PlaylistOutcome, SourceError> {
    // 0) 若该频道有存活的 control WS 守护，优先复用它缓存的 master 清单地址
    //    （这条 WS 活着 → 采集层拉子清单/分片不会被 403）。守护存在时**绝不**
    //    再自开 control WS，否则并发会把彼此的 token 弄死；改为等待守护就绪。
    tracing::debug!(channel = %channel_id, keeper_active = super::fc2_ws_keepalive::keeper_active(channel_id), "fc2 fetch_playlist 入口");
    if super::fc2_ws_keepalive::keeper_active(channel_id) {
        if let Some(p) = super::fc2_ws_keepalive::wait_playlist(channel_id, WS_TIMEOUT).await {
            match p {
                super::fc2_ws_keepalive::KeeperPlaylist::Ready { url, quality } => {
                    return Ok(PlaylistOutcome::Ready { url, quality });
                }
            }
        }
        // 守护在但超时没给出清单：多半是流还没就绪，返回错误让上层下轮重试，
        // 而不是自开第二条 WS 把守护踢成死 token。
        return Err(SourceError::Upstream(
            "fc2 守护暂未产出清单（录制中等待就绪）".into(),
        ));
    }
    let mut refresh_left = allow_refresh;
    loop {
        // 1) 先看短期缓存：抓到一份 token 后数秒内复用，避免并发/频繁重开 control WS
        //    把彼此的 token 弄死（FC2 会限制同一 Cookie 的 WS 会话并发）。
        if let Some(outcome) = cached_playlist(channel_id) {
            return Ok(outcome);
        }
        // 2) 持锁串行抓取：整段 control+WS 收清单串行执行。
        let outcome = {
            let _guard = ws_serial_guard().await;
            // 双检：等锁期间可能已有别的调用抓好了，直接复用。
            if let Some(outcome) = cached_playlist(channel_id) {
                return Ok(outcome);
            }
            fetch_playlist_once(ctx, channel_id, version, target).await
        };
        match outcome {
            // 锁已释放，此时再续期 Cookie，然后重试一次（不再继续续期）。
            Err(Fc2Attempt::NeedRefresh) if refresh_left => {
                refresh_left = false;
                if refresh_session(ctx).await {
                    continue;
                }
                return Err(SourceError::Auth("fc2 需要登录（Cookie 失效）".into()));
            }
            Err(Fc2Attempt::NeedRefresh) => {
                return Err(SourceError::Auth("fc2 需要登录（Cookie 失效）".into()));
            }
            Err(Fc2Attempt::Fatal(e)) => return Err(e),
            Ok(o) => {
                store_cached_playlist(channel_id, &o);
                return Ok(o);
            }
        }
    }
}

/// token 缓存 TTL：FC2 的 master/子清单 token 存活窗口较短（实测约 10s 级），
/// 取 5s 保守值——足够覆盖同一轮里 probe/resolve/stream_missing 的并发重入，
/// 又不会拿到真正过期的 token。
const PLAYLIST_CACHE_TTL_MS: i64 = 5_000;

/// channel → (抓取时间, 清单条目序列化快照)。只缓存 `Ready`，`Empty`/`Stopped`
/// 不入缓存（状态变化快，需要实时判定）。
/// 缓存条目类型：(抓取时刻 ms, 清单 URL, 画质档)。
type PlaylistCacheEntry = (i64, String, i64);
static PLAYLIST_CACHE: OnceLock<Mutex<HashMap<String, PlaylistCacheEntry>>> = OnceLock::new();

fn cached_playlist(channel_id: &str) -> Option<PlaylistOutcome> {
    let now = vigilrec_net::now_ms();
    let cache = PLAYLIST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let guard = cache.lock().ok()?;
    let (at, url, quality) = guard.get(channel_id)?;
    if now.saturating_sub(*at) < PLAYLIST_CACHE_TTL_MS {
        Some(PlaylistOutcome::Ready {
            url: url.clone(),
            quality: *quality,
        })
    } else {
        None
    }
}

fn store_cached_playlist(channel_id: &str, outcome: &PlaylistOutcome) {
    if let PlaylistOutcome::Ready { url, quality } = outcome {
        let cache = PLAYLIST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            guard.insert(
                channel_id.to_string(),
                (vigilrec_net::now_ms(), url.clone(), *quality),
            );
        }
    }
}

/// [`fetch_playlist`] 单次尝试的中间结果：`NeedRefresh` 表示遇到 4507（登录失效），
/// 需要由外层释放锁后续期重试。
enum Fc2Attempt {
    NeedRefresh,
    Fatal(SourceError),
}

impl From<Fc2Attempt> for SourceError {
    fn from(a: Fc2Attempt) -> Self {
        match a {
            Fc2Attempt::NeedRefresh => SourceError::Auth("fc2 需要登录（Cookie 失效）".into()),
            Fc2Attempt::Fatal(e) => e,
        }
    }
}

impl From<SourceError> for Fc2Attempt {
    /// `?` 在 [`fetch_playlist_once`] 内把普通 `SourceError` 视作致命错误。
    fn from(e: SourceError) -> Self {
        Fc2Attempt::Fatal(e)
    }
}

impl From<vigilrec_net::NetError> for Fc2Attempt {
    /// `?` 在 [`fetch_playlist_once`] 内把网络错误视作致命错误（经 `SourceError`）。
    fn from(e: vigilrec_net::NetError) -> Self {
        Fc2Attempt::Fatal(SourceError::from(e))
    }
}

/// 单次拉清单：getControlServer + control WS 收 `get_hls_information`。
/// **不加锁**（由 [`fetch_playlist`] 负责串行化）。遇 4507 返回 `NeedRefresh`，
/// 不在本函数内递归续期，以免持锁自锁。
async fn fetch_playlist_once(
    ctx: &AdapterCtx,
    channel_id: &str,
    version: &str,
    target: Option<i64>,
) -> Result<PlaylistOutcome, Fc2Attempt> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = fc2_headers(ctx);
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let orz = orz_from_cookie(ctx);
    let body = control_form(channel_id, version, &orz);
    let control_api = format!("{}/api/getControlServer.php", host_for(ctx));
    let resp = http.post(&control_api, &headers, body).await?;
    if !resp.is_success() {
        return Err(Fc2Attempt::Fatal(SourceError::Upstream(format!(
            "fc2 getControlServer HTTP {}",
            resp.status
        ))));
    }
    let ctrl: ControlResponse = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("fc2 getControlServer 解析失败: {e}")))?;
    if ctrl.url.trim().is_empty() {
        return Err(Fc2Attempt::Fatal(SourceError::Upstream(
            "fc2 getControlServer 未返回 WS 地址".into(),
        )));
    }

    // WS 握手沿用同一组头（Cookie 决定成人内容的登录身份）。
    let ws_url = build_control_ws_url(&ctrl.url, &ctrl.control_token).ok_or_else(|| {
        Fc2Attempt::Fatal(SourceError::Upstream(
            "fc2 getControlServer 未返回 WS 地址".into(),
        ))
    })?;

    let mut ws = http.websocket(&ws_url, &headers).await?;
    let result = async {
        ws.send_text(r#"{"name":"get_hls_information","arguments":{},"id":1}"#)
            .await?;
        let deadline = tokio::time::Instant::now() + WS_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(Fc2Attempt::Fatal(SourceError::Upstream(
                    "fc2 WS 等待清单超时".into(),
                )));
            }
            let wait = left.min(WS_MSG_TIMEOUT);
            let msg = tokio::time::timeout(wait, ws.recv_text())
                .await
                .map_err(|_| SourceError::Upstream("fc2 WS 收消息超时".into()))?;
            let Some(msg) = msg else {
                return Err(Fc2Attempt::Fatal(SourceError::Upstream(
                    "fc2 WS 提前关闭".into(),
                )));
            };
            let text = msg?;
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| SourceError::Upstream(format!("fc2 WS 消息不是 JSON: {e}")))?;
            match value.get("name").and_then(|v| v.as_str()).unwrap_or("") {
                "_response_" => {
                    let args = value.get("arguments").cloned().unwrap_or_default();
                    let info: HlsInfo = serde_json::from_value(args)
                        .map_err(|e| SourceError::Upstream(format!("fc2 WS 清单结构异常: {e}")))?;
                    // 空清单不报错：调用方要区分「停流」与「协议故障」。
                    return Ok(match pick_quality(&info, target) {
                        Some((url, quality)) => PlaylistOutcome::Ready { url, quality },
                        None => PlaylistOutcome::Empty,
                    });
                }
                "control_disconnection" => {
                    let code = value
                        .get("arguments")
                        .and_then(|a| a.get("code"))
                        .map(loose_i64)
                        .unwrap_or(0);
                    // 4507 = 登录失效。交给外层 [`fetch_playlist`] 释放锁后续期重试
                    // （不能在持锁状态下递归，否则自锁）。
                    if code == 4507 {
                        return Err(Fc2Attempt::NeedRefresh);
                    }
                    return Err(Fc2Attempt::Fatal(match code {
                        4101 => SourceError::Auth("fc2 付费节目，需购票/登录".into()),
                        4512 => SourceError::Upstream("fc2 多连接限制".into()),
                        _ => SourceError::Upstream(format!("fc2 WS 断开 code={code}")),
                    }));
                }
                // 平台明确说停止推流：在线但无流。
                "publish_stop" => return Ok(PlaylistOutcome::Stopped),
                _ => continue,
            }
        }
    }
    .await;
    ws.close().await;
    result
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
        let (channel, profile) = match fetch_channel(ctx, &id).await {
            Ok(v) => v,
            // 「无法判定」必须落成状态而不是探测错误：`Unknown` 不覆盖上次
            // 运行态，也不会被误当成离线/删号（docs/04 §2.1 硬口径 2）。
            Err(SourceError::Unknown(msg)) => {
                tracing::debug!(error = %msg, "fc2 探测无法判定，落 unknown");
                return Ok(Probe::offline(id.clone(), LiveStatus::Unknown));
            }
            // 503 限流是平台明确返回的风控态（对齐 refs ErrRateLimit 退避）：
            // 落成 RateLimited 状态而不是普通探测错误，面板能显示「限流中」。
            Err(SourceError::RateLimited { .. }) => {
                return Ok(Probe::offline(id.clone(), LiveStatus::RateLimited));
            }
            // 上游 5xx / 解析失败属于「无法判定」：落 unknown 保留上次状态，
            // 不挂面板红字、不计平台熔断；传输层错误仍按错误退避。
            Err(SourceError::Upstream(msg)) => {
                tracing::debug!(error = %msg, "fc2 探测无法判定，落 unknown");
                return Ok(Probe::offline(id.clone(), LiveStatus::Unknown));
            }
            Err(e) => return Err(e),
        };

        let live = loose_i64(&channel.is_publish) > 0;
        let streamer = profile
            .as_ref()
            .and_then(|p| p.name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let title = crate::htmlx::unescape(&channel.title);
        let cover = {
            let image = channel.image.trim();
            if image.is_empty() {
                None
            } else if image.starts_with("http://") || image.starts_with("https://") {
                Some(image.to_string())
            } else {
                Some(format!("{}{image}", host_for(ctx)))
            }
        };

        if !live {
            return Ok(Probe {
                status: LiveStatus::Offline,
                raw_status: Some(format!("is_publish={}", channel.is_publish)),
                flags: crate::types::ProbeFlags::NONE,
                title,
                streamer,
                cover,
                opaque: None,
            });
        }

        let channel_id_value = if channel.channelid.is_empty() {
            id
        } else {
            channel.channelid.clone()
        };
        // 在线时按 24h 周期做一次 Cookie 续期（对齐参考 cookiesRefreshDuration）。
        maybe_refresh_session(ctx).await;
        // Cookie 是否已失效：只有「配了 Cookie 且续期时的首页检查判定无 logout」
        // 才算失效，`0`（未检查）/网络失败都不会进这个分支。公开房不受影响
        // （分片本身不带 Cookie），受限内容则直接无法观看。
        let login_invalid = SESSION_VALID.load(std::sync::atomic::Ordering::Relaxed) == -1
            && !effective_cookie(ctx).is_empty();
        // 付费番組：`fee>0`（有料，扣点）或 `ticket_only>0`（门票）。
        // 这类房间即使在线也不该当公开房处理，更不该去 WS 拉清单——
        // 未购票时 WS 会直接回 4101，白跑一次还容易被误判成停流。
        let paid = is_paid(&channel);
        // 积分房（会员/按分钟扣点）置 POINT 位，供上层把「在线·积分」与「门票」区分。
        let mut flags = crate::types::ProbeFlags::NONE;
        if paid && is_point_room(&channel) {
            flags.insert(crate::types::ProbeFlags::POINT);
        }
        // 接口说在线 ≠ 真有流：主播断流/编码器掉线时 `is_publish` 仍为 1。
        // 用一次 control+WS 清单检查（30s 缓存）补出「在线·停流」。
        let stalled = if paid {
            false
        } else {
            stream_missing(ctx, &channel_id_value, &channel.version).await
        };
        let status = if paid && login_invalid {
            // 受限内容 + 登录态失效：既拉不到流也无法确认能否观看，报「需登录」
            // 比报「门票」更可操作（用户该做的是换 Cookie，不是买票）。
            LiveStatus::AuthRequired
        } else if paid {
            if is_point_room(&channel) {
                LiveStatus::Point
            } else {
                LiveStatus::Ticket
            }
        } else if stalled {
            LiveStatus::Stalled
        } else {
            LiveStatus::Public
        };
        let opaque = ProbeData(serde_json::json!({
            "channel_id": channel_id_value,
            "version": channel.version,
            "title": title,
            "is_adult": loose_i64(&channel.adult) > 0,
        }));
        Ok(Probe {
            status,
            raw_status: Some(format!(
                "is_publish={}{}{}{}",
                channel.is_publish,
                if paid { ",paid=1" } else { "" },
                if stalled { ",stream=missing" } else { "" },
                if login_invalid { ",login=invalid" } else { "" }
            )),
            flags,
            title,
            streamer,
            cover,
            opaque: Some(opaque),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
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

        // 目标画质（对齐参考 `--quality`）：精确档不可用时按「先降后升」选最近的，
        // 可用 `extra.quality_wait_secs` 在开播初期等更高档出现（参考默认最多等
        // 60 次 × 10s，我们默认 0=不等，避免开录被拖住）。
        let target = ctx
            .platform_cfg()
            .and_then(|c| c.extra.get("quality"))
            .and_then(|s| parse_quality_target(s));
        let wait_secs = ctx
            .platform_cfg()
            .and_then(|c| c.extra.get("quality_wait_secs"))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .min(120);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        // 开录路径保留原来的错误语义：`publish_stop` 是正常下播，空清单是上游异常。
        let url = loop {
            match fetch_playlist(ctx, channel_id, version, target, true).await? {
                PlaylistOutcome::Ready { url, quality } => {
                    let want_more = target.is_some_and(|t| quality != t);
                    if want_more && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                    break url;
                }
                PlaylistOutcome::Stopped => return Err(SourceError::Offline),
                PlaylistOutcome::Empty => {
                    return Err(SourceError::Upstream("fc2 WS 未返回可用清单".into()))
                }
            }
        };

        Ok(StreamPlan::Hls(HlsPlan {
            // 单连接顺序拉片：对齐 `refs/fc2-live-dl-go/hls/hls_downloader.go::Read`
            // ——`fillQueue` goroutine 只负责抓清单/URL（`urlsChan` 容量 10 做背压），
            // 真正的分片下载在 Read 主循环里 `for { case url := <-urlsChan: hls.download(...) }`
            // 串行执行，没有并发预取。
            single_connection: true,
            url,
            alternates: Vec::new(),
            // 分片在 `media-worker*.live.fc2.com`，URL 自带 `?time=&hash=` 签名，
            // **绝不能带登录 Cookie**：实测同一分片「不带 cookie=200、带 cookie=403」，
            // 主站 cookie（PHPSESSID/fcu/fgcv 等）会让分片服务器判成跨站请求拒绝。
            // capture 侧清单/密钥/分片下载统一用 `HlsPlan.headers`，故这里只放
            // referer/origin，**不放 cookie**。master/子清单本身靠 URL 里的 c/d token
            // 鉴权，也不需要 cookie（子清单不带 cookie 也能 200）。
            headers: vec![
                ("referer".into(), format!("{}/", host_for(ctx))),
                ("origin".into(), host_for(ctx)),
            ],
            // 清单/分片与控制接口同属 FC2 域，沿用 api 腿出口（日本代理通常只需一条）。
            proxy: ProxyLeg::Api,
            keys: HlsKeys::PLAIN,
            // `url` 现在是 master 清单（见 pick_quality），capture 侧按此策略从
            // `#EXT-X-STREAM-INF` 选一条 media 子清单再拉。目标画质走 MaxHeight：
            // 150Kbps→144p、400Kbps→240p、1.2Mbps→360p、2Mbps→480p、3Mbps→720p，
            // 不设目标或 sound 档则取最高码率（HighestBitrate）。
            variant: {
                let target = ctx
                    .platform_cfg()
                    .and_then(|c| c.extra.get("quality"))
                    .and_then(|s| parse_quality_target(s));
                match target {
                    Some(90) | None => VariantPolicy::HighestBitrate,
                    Some(t) => VariantPolicy::MaxHeight(match t {
                        10 => 144,
                        20 => 240,
                        30 => 360,
                        40 => 480,
                        50 => 720,
                        _ => 720,
                    }),
                }
            },
        }))
    }
}

// ===== 在线房间列表（对齐 fc2-live-dl-go `FindUnrestrictedStream` 的接口） =====

/// 列表分区：成人（`/adult/contents/allchannellist.php`）与全站普通区。
pub const FC2_ROOM_TABS: &[&str] = &["adult", "all"];

/// 单页上限（上游一次返回全量，本地分页）。
pub const FC2_ROOM_LIMIT_MAX: u32 = 120;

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
        let base = host_for(ctx);
        let (api, adult) = match tab.as_str() {
            "adult" => (format!("{base}/adult/contents/allchannellist.php"), true),
            "all" => (format!("{base}/contents/allchannellist.php"), false),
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
        // 统一缓存：整份列表按分区缓存 60s；过期必回源（准），失败才退旧快照（快）。
        let all = list_cache()
            .get_or_load(&tab, || fetch_all_rooms(ctx, &api, adult))
            .await?;
        let total = all.len() as u64;
        let start = (offset as usize).min(all.len());
        let end = (start + limit as usize).min(all.len());
        Ok((all[start..end].to_vec(), total))
    }
}

/// 在线列表缓存（统一 [`crate::adapters::list_cache::ListCache`]）：整份列表按
/// 分区（`adult`/`all`）缓存 60s。
static LIST_CACHE: OnceLock<crate::adapters::list_cache::ListCache<Vec<Fc2Room>>> = OnceLock::new();
const LIST_TTL: Duration = Duration::from_secs(60);

fn list_cache() -> &'static crate::adapters::list_cache::ListCache<Vec<Fc2Room>> {
    LIST_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

/// 不带缓存的全量拉取（统一缓存的回源实现）。
async fn fetch_all_rooms(
    ctx: &AdapterCtx,
    api: &str,
    adult: bool,
) -> Result<Vec<Fc2Room>, SourceError> {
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
    let base = host_for(ctx);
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
                url: format!("{base}{path}"),
                title: crate::htmlx::unescape(&c.title),
                name: crate::htmlx::unescape(&c.name),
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
    Ok(rooms)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 登录态判据：出现 SSO 登录表单（`id.fc2.com/login`）= 未登录；
    /// 骨架页（两样都没有）按已登录处理，避免误报。
    #[test]
    fn login_anchor_is_sso_form() {
        assert!(!is_logged_in(
            r#"<form action="https://id.fc2.com/login" method="post">"#
        ));
        assert!(is_logged_in(r#"<a href="/logout/">ログアウト</a>"#));
        assert!(is_logged_in("<html><body></body></html>"));
        assert!(is_logged_in(""));
    }

    #[test]
    fn quality_target_parse_and_pick() {
        assert_eq!(parse_quality_target("3Mbps"), Some(50));
        assert_eq!(parse_quality_target("sound"), Some(90));
        assert_eq!(parse_quality_target(""), None);
        let info: HlsInfo = serde_json::from_value(serde_json::json!({
            "playlists": [
                { "mode": 20, "url": "b.m3u8" },
                { "mode": 30, "url": "a.m3u8" },
                { "mode": 50, "url": "c.m3u8" }
            ]
        }))
        .unwrap();
        // 目标 2Mbps 缺失：先降档（1.2Mbps），而不是升到 3Mbps。
        assert_eq!(
            pick_quality(&info, Some(40)),
            Some(("a.m3u8".to_string(), 30))
        );
        // 无目标：最高档。
        assert_eq!(pick_quality(&info, None), Some(("c.m3u8".to_string(), 50)));
    }

    #[test]
    fn paid_flags_map_to_ticket() {
        let paid: ChannelData = serde_json::from_value(serde_json::json!({ "fee": 1 })).unwrap();
        assert!(is_paid(&paid));
        let ticket: ChannelData =
            serde_json::from_value(serde_json::json!({ "ticket_only": 1 })).unwrap();
        assert!(is_paid(&ticket));
        let free: ChannelData =
            serde_json::from_value(serde_json::json!({ "fee": 0, "ticket_only": 0 })).unwrap();
        assert!(!is_paid(&free));
        // 会员/积分直播（login_only>0）：未授权 WS 回 4508，必须归为受限房。
        let login: ChannelData =
            serde_json::from_value(serde_json::json!({ "login_only": 2 })).unwrap();
        assert!(is_paid(&login));
        let premium: ChannelData =
            serde_json::from_value(serde_json::json!({ "is_premium": 1 })).unwrap();
        assert!(is_paid(&premium));
    }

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
        assert_eq!(
            pick_quality(&info, None).map(|(u, _)| u).as_deref(),
            Some("b")
        );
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
        assert_eq!(
            pick_quality(&info, None).map(|(u, _)| u).as_deref(),
            Some("mid-sound")
        );
    }

    #[test]
    fn prefers_master_playlist_entry() {
        // FC2 新版 WS 同时给 master（mode 0/1/2）与 media 直链（mode 2x/3x/4x/9x）。
        // media 直链 token 是死的（403），必须让 capture 走 master → select_variant。
        let info: HlsInfo = serde_json::from_value(serde_json::json!({
            "playlists": [
                { "mode": 0, "url": "https://x/a/stream/1/0/master_playlist?targets=20,30,40,90&c=tok" },
                { "mode": 20, "url": "https://x/a/stream/1/20/playlist?c=dead" },
                { "mode": 30, "url": "https://x/a/stream/1/30/playlist?c=dead" },
                { "mode": 40, "url": "https://x/a/stream/1/40/playlist?c=dead" },
                { "mode": 90, "url": "https://x/a/stream/1/90/playlist?c=dead" }
            ]
        }))
        .unwrap();
        // 无论目标档位，都返回 master 入口；quality 报 0 表示交由 variant 选档。
        for t in [None, Some(30), Some(40), Some(90)] {
            let (u, q) = pick_quality(&info, t).unwrap();
            assert!(u.contains("master_playlist"), "应选 master，实得 {u}");
            assert_eq!(q, 0);
        }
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
        assert_eq!(crate::htmlx::unescape("A &amp; B"), "A & B");
        assert_eq!(crate::htmlx::unescape("&lt;x&gt; &#39;q&#39;"), "<x> 'q'");
        assert_eq!(crate::htmlx::unescape("100% &unknown;"), "100% &unknown;");
    }

    /// 只回固定状态码的假客户端（fc2 probe 的打点只关心 memberApi 的 HTTP 状态）。
    struct StatusClient(u16);

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for StatusClient {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Ok(vigilrec_net::HttpResponse {
                status: self.0,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Ok(vigilrec_net::HttpResponse {
                status: self.0,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Ok(self.0)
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

    /// G4：fc2 的 404/410 必须落 `unknown`，既不能判离线，也不能判删号。
    #[tokio::test]
    async fn probe_404_is_unknown() {
        let client: std::sync::Arc<dyn vigilrec_net::HttpClient> =
            std::sync::Arc::new(StatusClient(404));
        let cfg = std::sync::Arc::new(vigilrec_config::Config::default());
        let ctx = AdapterCtx::bare(client, cfg, "fc2");
        let room = RoomRef {
            platform: "fc2",
            url: "https://live.fc2.com/12345678/",
            name: "",
        };
        let p = Fc2.probe(&ctx, &room).await.unwrap();
        assert_eq!(p.status, LiveStatus::Unknown);
        assert!(!p.live());
    }
}
