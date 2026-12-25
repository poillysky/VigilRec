//! Pandatv 适配器（`pandalive.co.kr`，原 WinkTV）。
//!
//! 主参考：
//! - `refs/yt-dlp-master/yt_dlp/extractor/pandatv.py`
//! - `refs/streamlink-master/src/streamlink/plugins/pandalive.py`
//! - `refs/streamget-main/streamget/platforms/pandatv/live_stream.py`
//!
//! WinkTV 于 2025-06-02 停服并入 Pandatv，接口路径不变，只换域名：
//! 1. `POST https://api.pandalive.co.kr/v1/member/bj`
//!    （form `userId={id}&info=media fanGrade`）→ `bjInfo`；响应含 `media` 即在播。
//! 2. `POST https://api.pandalive.co.kr/v1/live/play`
//!    （form `action=watch&userId={id}&password={pwd}&shareLinkType=`）
//!    → `PlayList.hls[0].url`（回退 `hls2` / `hls3`）。
//! 3. `errorData.code`：`castEnd`→离线；`needAdult`/`needLogin`→需登录；
//!    `needPw`/`wrongPw`→私密；`needCoinPurchase`/`needUnlimitItem`→付费（`ticket`，
//!    扣币房另置 `POINT`）。响应里没有 `media` 即没流（对齐 streamlink 只认
//!    `media`），判离线而不是停流。
//! 4. `GET https://api.pandalive.co.kr/v1/live/index?searchVal=&adultShowYN=Y`
//!    `&orderBy=&liveType=live&onlyNewBj=&onlyRealTimeYN=&offset=&limit=`
//!    → 在线房间列表（分页字段 `page.total`）。参数名取自 APK 4.11.4 的
//!    Retrofit 定义，`orderBy` 取值取自 `LiveOrderType` 枚举（realtime /
//!    newbj / hot / new），见 [`order_params`]。
//!
//! 登录走 APP 通道（复刻官方 APK `autoLogin`）：UA/X-Device-Info 以 APP 身份发
//! `POST /v1/member/login`（表单仅 `id/pw`，无 recaptcha），见 `docs/04`。

use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::RoomSummary;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// Pandatv 适配器。
pub struct PandaTv;

/// 出厂入口域名（`platforms_cfg.pandatv.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://www.pandalive.co.kr";
/// 接口域名（参考实现写死，不随入口域名变化）。
const API: &str = "https://api.pandalive.co.kr";

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 从 URL 或裸 id 取 userId；同时返回 `pwd` 查询参数。
///
/// 支持 `https://www.pandalive.co.kr/play/{id}`、移动端子域、
/// 旧式 `/live/play/{id}` 与裸用户名。
fn room_id(url: &str) -> Result<(String, String), SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("pandatv 房间为空".into()));
    }
    let (head, query) = u.split_once('?').unwrap_or((u, ""));
    let head = head.trim_end_matches('/');
    let id = if head.contains('/') {
        head.split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or("")
            .to_string()
    } else {
        head.to_string()
    };
    if id.is_empty() || id.eq_ignore_ascii_case("play") {
        return Err(SourceError::Unsupported(format!(
            "无法解析 pandatv 用户 id: {url}"
        )));
    }
    let pwd = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "pwd")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    Ok((id, pwd))
}

/// 进程内登录态（`Set-Cookie` 拼接）。配置里直接填 `cookie` 时优先用配置值；
/// 否则用 `username`/`password` 调 `/v1/member/login` 自动登录一次并复用。
static PD_SESSION: std::sync::OnceLock<tokio::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn session_cell() -> &'static tokio::sync::Mutex<Option<String>> {
    PD_SESSION.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// 断流轻量刷新所需的媒体凭据（`live/play` 时拿到）。
///
/// `live/url` 的 token/t 不是 `live/play` 顶层的 `token`，而是
/// `chatServer.token` + `chatServer.t`（APK `j3.getBroadcastUrl` 调用直证，
/// 实测顶层 token 会回 400「토큰 정보가 올바르지 않습니다」）。
#[derive(Clone)]
struct MediaSession {
    media_code: String,
    token: String,
    t: i64,
    at: Instant,
}

type MediaSessionMap = tokio::sync::Mutex<std::collections::HashMap<String, MediaSession>>;
static MEDIA_SESSIONS: std::sync::OnceLock<MediaSessionMap> = std::sync::OnceLock::new();

/// 凭据缓存时限：超过后多半已随上游会话失效，直接走 probe 慢路径重探。
const MEDIA_SESSION_TTL: Duration = Duration::from_secs(600);

fn media_sessions() -> &'static MediaSessionMap {
    MEDIA_SESSIONS.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashMap::new()))
}

/// APK 通道 UA 模板（反编译 4.11.4 `AppDataConfig.getAppUserAgent`：
/// `kr.co.pandatv.player/4.11.4 (Android <ver>; <model>; <brand> <device>; <lang>) [AndroidAPP;…]`）。
const APP_UA: &str = "kr.co.pandatv.player/4.11.4 (Android 13; sdk_gphone64_x86_64; \
                      Google sdk_gphone64_x86_64; en) \
                      [AndroidAPP;kr.co.pandatv.player/4.11.4;playstore;player;]";

/// `X-Device-Info` 的 `i` 段：APK 用 `base64(android_id)`，取不到时回落 `base64(UUID)`。
/// 这里固定一个随机 UUID 的 base64，模拟一台稳定设备（进程内不变）。
const APP_DEVICE_ID_B64: &str = "OGYxNGZjMTgtYTVhNC00MzJmLThkMGItN2U4MzM4YjM0NjAx";

/// 登录后的 `userIdx`（`X-Device-Info.ui`）。
///
/// APK 的 `HeaderDataManager` 在登录成功后把 `ui` 从 0 更新为真实 userIdx，
/// 后续每个请求都带它；这是服务端把「会话 ↔ 设备 ↔ 用户」绑在一起的依据。
/// 本项目如果一直发 `ui:0`，短时间能过 `login_info`，但列表等接口会把会话
/// 降级成匿名（`loginInfo.isLogin=false`，无 19+ 房间）。
static USER_IDX: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// APP 通道的 `X-Device-Info` 头值（登录与登录态查询必须一致，服务端按它
/// 把会话绑定到「APP 设备」；缺了它 `login_info` 会返回 `isLogin=false`，
/// 裸头更是直接 444）。`ui` 登录后为真实 userIdx，未登录为 0。
fn app_device_info() -> String {
    let ui = USER_IDX.load(std::sync::atomic::Ordering::Relaxed);
    format!(
        r#"{{"t":"android","v":"4.11.4","p":"kr.co.pandatv.player","i":"{APP_DEVICE_ID_B64}","s":"playstore","ui":{ui}}}"#
    )
}

/// 登录（复刻官方 APK `RequestLoginUsecase.autoLogin`：表单只有 `id/pw`，
/// 不带 recaptcha——APK 每次冷启动静默重登从不带 token，服务端放行 APP 头请求）。
///
/// 外层保证会话 Cookie **真正可用**：直连偶发只拼出 4 条（丢 `sessKey`/
/// `partner`/`userLoginIdx`），此时 JSON 里明明有 `sessKey`，但 Cookie 头不可用。
/// 残缺 Cookie 一旦进缓存，接下来整轮查询都会报「未登录」。
///
/// 只校验键名不够——键名齐了也可能会话本身无效。这里拿到 Cookie 后立刻用
/// 它打一次 `login_info` 做端到端验证，`isLogin=false` 同样重试；最多 3 次，
/// 保证 `session_cookie` 缓存的第一份会话就是可用的。
async fn login(ctx: &AdapterCtx, id: &str, pw: &str) -> Result<String, SourceError> {
    let mut last: Option<String> = None;
    for attempt in 1..=3 {
        let cookie = login_once(ctx, id, pw).await?;
        if !has_sess_key(&cookie) {
            let keys: Vec<&str> = cookie
                .split(';')
                .filter_map(|kv| kv.trim().split_once('=').map(|(k, _)| k))
                .collect();
            tracing::warn!(
                attempt,
                cookie_keys = %keys.join(","),
                "pandatv 登录响应 Cookie 缺 sessKey（残缺），重试"
            );
            last = Some(cookie);
            continue;
        }
        if verify_session(ctx, &cookie).await {
            // 匿名口径缓存的列表缺 19+ 房间，登录成功后必须立刻让它失效，
            // 否则前端最长 60s 仍显示「房间不全」的旧列表。
            clear_list_cache().await;
            return Ok(cookie);
        }
        tracing::warn!(
            attempt,
            "pandatv 登录 Cookie 端到端校验未通过（login_info 判未登录），重试"
        );
        last = Some(cookie);
    }
    // 多次仍失败：把 Cookie 交给上层（会话自愈）处置，不误报成账号密码错误。
    Ok(last.unwrap_or_default())
}

/// 用一份 Cookie 立即查 `login_info`，确认服务端确实认这份会话。
///
/// 不能复用 [`post_form_app`]：它经 `pd_headers` 调 `session_cookie`，会拿
/// 到旧缓存（正在验证的这份反而不生效），且登录尚未写缓存会形成递归。
async fn verify_session(ctx: &AdapterCtx, cookie: &str) -> bool {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let host = host(ctx);
    let headers = vec![
        ("referer".into(), format!("{host}/")),
        ("origin".into(), host),
        ("accept".into(), "application/json, text/plain, */*".into()),
        ("user-agent".into(), APP_UA.into()),
        ("x-device-info".into(), app_device_info()),
        (
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
        ("cookie".into(), cookie.to_string()),
    ];
    let resp = match http
        .post(&format!("{API}/v1/member/login_info"), &headers, Vec::new())
        .await
    {
        Ok(r) if (200..300).contains(&r.status) => r,
        Ok(r) => {
            tracing::warn!(status = r.status, "pandatv 登录校验非 2xx");
            return false;
        }
        Err(e) => {
            tracing::warn!(error = %e, "pandatv 登录校验请求失败");
            return false;
        }
    };
    serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|j| {
            j.pointer("/loginInfo/userInfo/isLogin")
                .and_then(|v| v.as_bool())
        })
        .unwrap_or(false)
}

/// 单次登录请求：打 `/v1/member/login`，把 `Set-Cookie` 逐条拼成 Cookie 头。
async fn login_once(ctx: &AdapterCtx, id: &str, pw: &str) -> Result<String, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let headers = vec![
        ("accept".into(), "application/json, text/plain, */*".into()),
        (
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
        ("user-agent".into(), APP_UA.into()),
        ("x-device-info".into(), app_device_info()),
    ];
    let body = vigilrec_net::form_encode(&[("id", id), ("pw", pw)]);
    let resp = http
        .post(&format!("{API}/v1/member/login"), &headers, body)
        .await?;
    let code = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|j| {
            j.pointer("/errorData/code")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    if !(200..300).contains(&resp.status) {
        if code.as_deref() == Some("recaptcha") {
            // APP 通道也被风控时的兜底文案：仍以 Cookie 导入收尾
            return Err(SourceError::Auth(
                "pandatv 登录触发人机校验（reCAPTCHA），APP 通道不可用；\
                 请在浏览器登录 pandalive.co.kr 后，把整段 Cookie 填进本页 Cookie 字段"
                    .into(),
            ));
        }
        return Err(SourceError::Auth(format!(
            "pandatv 登录 HTTP {}",
            resp.status
        )));
    }
    let parsed = serde_json::from_slice::<serde_json::Value>(&resp.body).ok();
    // 成功判据是 `loginInfo.sessKey` 存在（对齐 pandatvjs `index.js`）。
    let ok = parsed.as_ref().is_some_and(|j| {
        j.pointer("/loginInfo/sessKey")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
    });
    if !ok {
        return Err(SourceError::Auth(
            "pandatv 登录失败（账号或密码错误）".into(),
        ));
    }
    // 对齐 APK `HeaderDataManager`：登录成功后把 `X-Device-Info.ui` 更新为
    // 真实 userIdx，后续请求都带它（服务端按「设备 + 用户」绑定会话）。
    if let Some(idx) = parsed
        .as_ref()
        .and_then(|j| j.pointer("/loginInfo/userInfo/idx"))
        .and_then(|v| v.as_i64())
    {
        USER_IDX.store(idx, std::sync::atomic::Ordering::Relaxed);
    }
    // 多个 Set-Cookie 逐条取 `k=v`，拼成 Cookie 头。
    //
    // 注意：HTTP 库会把同名的多个 `Set-Cookie` 合并成一个 header 值，用
    // `", "` 连接。直接 `split(';')` 只留下第一条，会话 cookie 会残缺
    // （实测 6 条只拿到 4 条，丢 `partner`/`userLoginIdx`）。
    let mut jar = Vec::new();
    // 诊断：区分「响应头本身只有 N 条」与「解析把条数弄丢」。
    let mut set_cookie_headers = 0usize;
    let mut set_cookie_lens: Vec<usize> = Vec::new();
    for (k, v) in &resp.headers {
        if !k.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        set_cookie_headers += 1;
        set_cookie_lens.push(v.len());
        for one in split_set_cookie(v) {
            if let Some(pair) = one.split(';').next() {
                let pair = pair.trim();
                if pair.contains('=') {
                    jar.push(pair.to_string());
                }
            }
        }
    }
    if jar.is_empty() {
        return Err(SourceError::Auth("pandatv 登录未返回 Cookie".into()));
    }
    // 只记键名，不记值（含 sessKey，属凭据）。
    let keys: Vec<&str> = jar
        .iter()
        .filter_map(|c| c.split_once('=').map(|(k, _)| k))
        .collect();
    let cookie = jar.join("; ");
    tracing::info!(
        set_cookie_headers,
        set_cookie_lens = ?set_cookie_lens,
        jar_len = jar.len(),
        cookie_keys = %keys.join(","),
        has_sess_key = has_sess_key(&cookie),
        "pandatv 登录响应"
    );
    Ok(cookie)
}

/// 取当前会话 Cookie：配置 `cookie` > 进程内登录缓存 > 自动登录。
async fn session_cookie(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    if !pc.cookie.trim().is_empty() {
        return Some(pc.cookie.clone());
    }
    if pc.username.trim().is_empty() || pc.password.is_empty() {
        tracing::debug!("pandatv 未配置账号/密码且 cookie 为空，按未登录继续");
        return None;
    }
    let cell = session_cell();
    let mut guard = cell.lock().await;
    if let Some(c) = guard.as_ref() {
        return Some(c.clone());
    }
    match login(ctx, pc.username.trim(), &pc.password).await {
        Ok(c) => {
            *guard = Some(c.clone());
            Some(c)
        }
        // 登录失败不阻断匿名列表/探测，按未登录继续。但必须留痕：这里吞掉
        // 错误的话，前端只会看到「未登录」，既无法区分账号错还是风控/网络。
        Err(e) => {
            tracing::warn!(error = %e, "pandatv 自动登录失败，本轮按未登录继续");
            None
        }
    }
}

/// 登录态三态（对齐 SODALive-Monitor `LoginInfoResult`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoginState {
    /// 服务端明确已登录。
    pub is_login: bool,
    /// 账号 19+ 认证（浏览 19+ 房间的唯一判据）。
    pub is_adult: bool,
    /// 平台内部用户 id。
    pub idx: Option<i64>,
    /// 请求本身失败（网络/风控）。`net_fail ≠ 未登录`，不得据此清登录缓存。
    pub net_fail: bool,
}

/// 拆一个 `Set-Cookie` header 值里的多条 cookie。
///
/// 按「逗号后紧跟 `name=`」的形态切分：`Expires=Wed, 21 Oct 2015 07:28:00 GMT`
/// 这种日期续行逗号后是 `21 Oct …`，首个 token 后没有 `=`，不会被误切。
fn split_set_cookie(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, _) in v.match_indices(',') {
        let rest = v[i + 1..].trim_start();
        let name = match rest.split_once('=') {
            Some((n, _)) => n.trim(),
            None => "",
        };
        let is_new = !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'));
        if is_new {
            out.push(&v[start..i]);
            start = i + 1;
        }
    }
    out.push(&v[start..]);
    out
}

/// Cookie 头里是否带 `sessKey`（凭证判据，对齐 SODALive-Monitor `hasSession`）。
fn has_sess_key(cookie: &str) -> bool {
    cookie.split(';').any(|kv| {
        kv.trim()
            .split_once('=')
            .is_some_and(|(k, v)| k.trim() == "sessKey" && !v.trim().is_empty())
    })
}

/// 自愈重登冷却（毫秒）：服务端判会话失效后，两次重登的最小间隔。
///
/// 前端会周期性轮询 `/api/platforms/pandatv/state`，不设冷却的话每次轮询
/// 都会打一次 `/v1/member/login`，既浪费又会触发登录风控。
const HEAL_MIN_INTERVAL_MS: i64 = 60_000;

/// 上次自愈重登的时间戳（毫秒）。
static LAST_HEAL_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// 登录态查询（含会话自愈）。
///
/// 实测 pandalive 的 `sessKey` 会被服务端单方面回收：登录后 1~2 分钟
/// `login_info` 就回 `isLogin=false`，而进程内缓存永不过期——不自愈的话
/// 前端会一直显示「未登录」直到重启进程。
///
/// 自愈条件严格对齐三态语义：
/// - `net_fail=true`（网络/风控失败）→ 不动缓存，原样返回；
/// - 配置导入的 Cookie → 不动，可能是用户刻意准备的另一台设备会话；
/// - 刚登录拿到的会话也判未登录（账号本身无权限）→ 不自愈，避免无效循环。
pub async fn login_state(ctx: &AdapterCtx) -> LoginState {
    let had_cache = session_cell().lock().await.is_some();
    let st = login_state_once(ctx).await;
    if st.is_login || st.net_fail || !had_cache {
        return st;
    }
    let Some(pc) = ctx.platform_cfg() else {
        return st;
    };
    // 手工导入的 Cookie 不覆盖；无账密也无从重登。
    if !pc.cookie.trim().is_empty() || pc.username.trim().is_empty() || pc.password.is_empty() {
        return st;
    }
    let now = vigilrec_net::now_ms();
    let last = LAST_HEAL_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < HEAL_MIN_INTERVAL_MS {
        return st;
    }
    // CAS 抢占冷却窗口：并发轮询只允许一个协程触发重登。
    if LAST_HEAL_MS
        .compare_exchange(
            last,
            now,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        return st;
    }
    tracing::info!("pandatv 会话被服务端判失效（is_login=false），清缓存并重登自愈");
    *session_cell().lock().await = None;
    login_state_once(ctx).await
}

/// 单次登录态查询：`POST /v1/member/login_info`（空表单，带 Cookie）。
///
/// `net_fail=true` 不清登录缓存、不判死会话；匿名（无 Cookie）直接返回未登录。
async fn login_state_once(ctx: &AdapterCtx) -> LoginState {
    let Some(cookie) = session_cookie(ctx).await else {
        tracing::warn!("pandatv 登录态查询：无可用会话 Cookie，判未登录");
        return LoginState {
            is_login: false,
            is_adult: false,
            idx: None,
            net_fail: false,
        };
    };
    if !has_sess_key(&cookie) {
        // 配置导入的 Cookie 缺 sessKey = 无凭证，服务端查询也只会未登录。
        tracing::warn!("pandatv 登录态查询：会话 Cookie 缺 sessKey，判未登录");
        return LoginState {
            is_login: false,
            is_adult: false,
            idx: None,
            net_fail: false,
        };
    }
    let cookie_keys: Vec<&str> = cookie
        .split(';')
        .filter_map(|kv| kv.trim().split_once('=').map(|(k, _)| k))
        .collect();
    tracing::info!(
        cookie_keys = %cookie_keys.join(","),
        cookie_len = cookie.len(),
        "pandatv 登录态查询使用 Cookie"
    );
    match post_form_app(ctx, &format!("{API}/v1/member/login_info"), None, &[]).await {
        Ok(resp) if (200..300).contains(&resp.status) => {
            // 解析失败必须与「未登录」区分开：`unwrap_or_default()` 会把一份
            // 非 JSON 响应静默变成 `isLogin=false`，上层看到的就是「账号未通过
            // 19+ 认证」，完全指错方向。
            let j: serde_json::Value = match serde_json::from_slice(&resp.body) {
                Ok(j) => j,
                Err(e) => {
                    tracing::warn!(
                        body_len = resp.body.len(),
                        error = %e,
                        "pandatv 登录态响应解析失败，按核对失败处理"
                    );
                    return LoginState {
                        is_login: false,
                        is_adult: false,
                        idx: None,
                        net_fail: true,
                    };
                }
            };
            let ui = j.pointer("/loginInfo/userInfo");
            let st = LoginState {
                is_login: ui
                    .and_then(|u| u.get("isLogin"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                is_adult: ui
                    .and_then(|u| u.get("isAdult"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                idx: ui.and_then(|u| crate::jsonx::as_i64(u.get("idx"))),
                net_fail: false,
            };
            // 19+ 判定错一次就要查半天，把上游原始字段与解析结果一起留痕。
            tracing::info!(
                is_login = st.is_login,
                is_adult = st.is_adult,
                raw_is_login = %ui
                    .and_then(|u| u.get("isLogin"))
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                raw_is_adult = %ui
                    .and_then(|u| u.get("isAdult"))
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                has_user_info = ui.is_some(),
                message = %j
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                "pandatv 登录态查询完成"
            );
            st
        }
        // 非 2xx / 解析失败一律按请求失败处理，不动登录缓存。
        Ok(resp) => {
            tracing::warn!(status = resp.status, "pandatv 登录态查询非 2xx");
            LoginState {
                is_login: false,
                is_adult: false,
                idx: None,
                net_fail: true,
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "pandatv 登录态查询请求失败");
            LoginState {
                is_login: false,
                is_adult: false,
                idx: None,
                net_fail: true,
            }
        }
    }
}

/// 强制重新登录：忽略进程内缓存，用配置账密重打 `/v1/member/login`。
pub async fn force_login(ctx: &AdapterCtx) -> Result<String, SourceError> {
    let pc = ctx
        .platform_cfg()
        .ok_or_else(|| SourceError::Auth("pandatv 未配置平台".into()))?;
    if pc.username.trim().is_empty() || pc.password.is_empty() {
        return Err(SourceError::Auth("pandatv 未配置账号或密码".into()));
    }
    let cookie = login(ctx, pc.username.trim(), &pc.password).await?;
    *session_cell().lock().await = Some(cookie.clone());
    Ok(cookie)
}

/// 接口请求头。`referer` 缺省用根域，`live/play` 传房间页
/// （streamlink `pandalive.py` 传 `Referer: self.url`）。
async fn pd_headers(ctx: &AdapterCtx, referer: Option<&str>) -> Vec<(String, String)> {
    let host = host(ctx);
    let referer = referer
        .map(str::to_string)
        .unwrap_or_else(|| format!("{host}/"));
    let mut h = vec![
        ("referer".into(), referer),
        ("origin".into(), host),
        ("accept".into(), "application/json, text/plain, */*".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        if !pc.language.is_empty() {
            h.push(("accept-language".into(), pc.language.clone()));
        }
    }
    if let Some(cookie) = session_cookie(ctx).await {
        h.push(("cookie".into(), cookie));
    }
    h
}

/// APP 通道请求头：[`pd_headers`] + `User-Agent` / `X-Device-Info`。
///
/// APK 的 OkHttp 拦截器给**每个** API 请求都注入这两个头；服务端按「APP
/// 设备」绑定会话，缺了它们同一份 Cookie 会被当成匿名：`login_info` 实测
/// 返回 `isLogin=false`（连 UA 都没有时直接 HTTP 444），列表实测退化为匿名
/// 口径（无 19+ 房间）。所有需要认登录态的接口都应走这条。
async fn app_headers(ctx: &AdapterCtx, referer: Option<&str>) -> Vec<(String, String)> {
    let mut headers = pd_headers(ctx, referer).await;
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("user-agent"));
    headers.push(("user-agent".into(), APP_UA.into()));
    headers.push(("x-device-info".into(), app_device_info()));
    headers
}

/// APP 通道表单 POST：补上 `User-Agent` / `X-Device-Info`。
///
/// `login_info`、`member/bj`、`live/play` 都必须走这条：pandalive 把会话绑定在
/// 「APP 设备」上，缺这两个头会按匿名处理（`login_info` 回 `isLogin=false`，
/// `live/play` 回 `needLogin`），表现和「账号没登录」一模一样。
async fn post_form_app(
    ctx: &AdapterCtx,
    url: &str,
    referer: Option<&str>,
    params: &[(&str, &str)],
) -> Result<vigilrec_net::HttpResponse, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = app_headers(ctx, referer).await;
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = vigilrec_net::form_encode(params);
    Ok(http.post(url, &headers, body).await?)
}

/// 档位策略：`extra.quality` 非 0 时取最接近该短边的变体，
/// 否则最高带宽（同 streamget `get_play_url_list` 按 BANDWIDTH 降序取 OD）。
fn variant_policy(ctx: &AdapterCtx) -> VariantPolicy {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("quality"))
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|h| *h > 0)
        .map(VariantPolicy::MaxHeight)
        .unwrap_or(VariantPolicy::HighestBitrate)
}

/// `errorData.code` → 语义态。
///
/// 付费房（`needCoinPurchase`/`needUnlimitItem`）归 `Ticket`/`Point`：yt-dlp 把两者当两个
/// 不同的「付费才能看」错误，与密码房（`needPw`/`wrongPw`）语义不同，混成 `Private`
/// 会让用户去查密码。本机没有购买凭据，`Ticket`/`Point` 同样不会开录；
/// 扣币房与 FC2 统一用 `Point`（积分）表示，同时保留 `POINT` 标志位兜底。
fn status_for_error(code: &str) -> Option<LiveStatus> {
    match code.trim() {
        "castEnd" => Some(LiveStatus::Offline),
        "needAdult" | "needLogin" => Some(LiveStatus::AuthRequired),
        "needPw" | "wrongPw" => Some(LiveStatus::Private),
        "needCoinPurchase" => Some(LiveStatus::Point),
        "needUnlimitItem" => Some(LiveStatus::Ticket),
        // 代理/机房 IP 被风控时 `live/play` 返回 403 + `errorData.code=block`。
        "block" => Some(LiveStatus::Restricted),
        _ => None,
    }
}

/// 从 `PlayList` 里按 `hls` → `hls2` → `hls3` 取第一条非空地址。
fn pick_hls(play: &serde_json::Value) -> Option<&str> {
    for key in ["hls", "hls2", "hls3"] {
        let url = play
            .get("PlayList")
            .and_then(|p| p.get(key))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(url) = url {
            return Some(url);
        }
    }
    None
}

/// 列表缓存：按 tab 分别缓存（不同 tab 的服务端排序参数不同，不能共用一份）。
///
/// 走统一 [`crate::adapters::list_cache::ListCache`]：60s 内直读；过期必回源
/// （准第一）；回源失败才退回 30 分钟内的旧快照。
static LIST_CACHE: std::sync::OnceLock<crate::adapters::list_cache::ListCache<Vec<RoomSummary>>> =
    std::sync::OnceLock::new();
const LIST_TTL: Duration = Duration::from_secs(60);

fn list_cache() -> &'static crate::adapters::list_cache::ListCache<Vec<RoomSummary>> {
    LIST_CACHE.get_or_init(|| {
        crate::adapters::list_cache::ListCache::new(
            LIST_TTL,
            crate::adapters::list_cache::MAX_STALE,
        )
    })
}

/// 清空列表缓存（登录态变化后调用，避免继续返回匿名口径的旧列表）。
async fn clear_list_cache() {
    list_cache().clear().await;
}

/// 是否需要账密维护会话。配置导入的 Cookie 不在此列（用户自己负责有效性）。
fn needs_login(ctx: &AdapterCtx) -> bool {
    ctx.platform_cfg().is_some_and(|p| {
        p.cookie.trim().is_empty() && !p.username.trim().is_empty() && !p.password.is_empty()
    })
}

/// 分类 → 服务端参数 `(orderBy, onlyNewBj, onlyRealTimeYN)`。
///
/// 逐字对齐 APK 4.11.4 `LiveOrderType.<clinit>`（`classes.dex` 反编译）：
/// `LATEST=new` / `NEW_BJ=newbj` / `POPULAR=hot` / `REAL_TIME=realtime` /
/// `VIEW_COUNT=viewcount`。`/v1/live/index` 的 `orderBy` 只认前四个 key：
/// 实测 `viewcount` 被忽略（与 `new` 完全同序），服务端真正按观众数排序的
/// 取值是 `user`（实测从第 3 条起严格降序，前 2 条为置顶推广位），故
/// `viewcount` 映射到 `user`。
///
/// 支持 `筛选:排序` 复合值（如 `realtime:viewcount`）：筛选维度只有
/// `all` / `realtime` / `newbj`（后两者是子集，实测 24 / 5 条），排序维度
/// `new` / `viewcount` 可与任意筛选自由组合（实测服务端接受
/// `orderBy=user&onlyNewBj=Y` 等组合）。
fn order_params(tab: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let (filter, order) = match tab.split_once(':') {
        Some((f, o)) => (f, Some(o)),
        None => (tab, None),
    };
    let order_by = match order {
        Some("new") => "new",
        Some("viewcount") => "user",
        // 排序段非法时整体拒绝：静默回退到筛选默认序会让前端「选了最新却是
        // 热门」，看起来像排序失效。
        Some(_) => return None,
        None => match filter {
            // 「全部」= APK 默认落地页（热门全集）
            "all" | "hot" => "hot",
            // 无时差 LIVE+：`orderBy=realtime`
            "realtime" => "realtime",
            // 新主播：`orderBy=newbj`
            "newbj" => "newbj",
            // 兼容旧的单维排序值
            "new" => "new",
            "viewcount" => "user",
            _ => return None,
        },
    };
    Some(match filter {
        // 无时差 LIVE+：`onlyRealTimeYN=Y` 由服务端按 RT 档筛（实测全 RT）
        "realtime" => (order_by, "N", "Y"),
        // 新主播：`onlyNewBj=Y`
        "newbj" => (order_by, "Y", "N"),
        "all" | "hot" | "new" | "viewcount" => (order_by, "N", "N"),
        _ => return None,
    })
}

/// 解析 `/v1/live/index` 一页：返回 `(房间, total)`。
fn parse_live_list(j: &serde_json::Value, base: &str) -> (Vec<RoomSummary>, u64) {
    let total = crate::jsonx::as_i64(j.pointer("/page/total"))
        .unwrap_or(0)
        .max(0) as u64;
    let mut out = Vec::new();
    let Some(list) = j.get("list").and_then(|v| v.as_array()) else {
        return (out, total);
    };
    for item in list {
        let id = item
            .get("userId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if id.is_empty() {
            continue;
        }
        if item.get("isLive").and_then(|v| v.as_bool()) == Some(false) {
            continue;
        }
        // 平台广告/推广流（`category="adt"`，实测 `isAdult=false`、`isLive=true`、
        // `title` 带 `[홍보]`）不是主播真实直播，不进房间列表。
        if item.get("category").and_then(|v| v.as_str()) == Some("adt") {
            continue;
        }
        let name = item
            .get("userNick")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let cover = ["thumbUrl", "ivsThumbnail", "userImg"]
            .into_iter()
            .filter_map(|k| item.get(k).and_then(|v| v.as_str()))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(ToString::to_string);
        let private = item.get("isPw").and_then(|v| v.as_bool()) == Some(true);
        // 19+ 角标只认上游明确的 `isAdult` 字段；`category="adt"` 是平台广告流
        // （实测 `isAdult=false`），不是分级，不能当成人判据。
        let adult = item.get("isAdult").and_then(|v| v.as_bool()) == Some(true);
        // 服务端置顶推广位：会被强制排在头部，人数可能低于后面的房间。
        let promoted = item.get("promotionYN").and_then(|v| v.as_str()) == Some("Y");
        out.push(RoomSummary {
            id: id.to_string(),
            name: name.to_string(),
            title: item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            cover,
            url: format!("{base}/play/{id}"),
            viewers: crate::jsonx::as_i64(item.get("user")).unwrap_or(0).max(0) as u64,
            status: if private { "private" } else { "public" }.to_string(),
            online: true,
            adult,
            promoted,
        });
    }
    (out, total)
}

async fn fetch_live_page(
    ctx: &AdapterCtx,
    order_by: &str,
    only_new_bj: &str,
    only_real_time: &str,
    offset: u32,
    limit: u32,
) -> Result<serde_json::Value, SourceError> {
    // **对齐 APK 真实请求**（反编译 `kj.a#a`）：列表是 `POST v1/live/index`
    // + `@FormUrlEncoded` + `@FieldMap`，body 固定六个字段（`LiveListRequestBody`：
    // offset/limit/orderBy/adultShowYN/onlyNewBj/onlyRealTimeYN）；`searchVal`、
    // `liveType` 都不是这个接口的参数，放进去反而会让请求偏离 APP 行为。
    // Cookie 由 OkHttp 的 `PersistentCookieJar` 自动携带，这里等价于 `app_headers`
    // 里注入的 Cookie 头。
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = app_headers(ctx, None).await;
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let cookie_has_sess = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .is_some_and(|(_, v)| has_sess_key(v));
    let offset_s = offset.to_string();
    let limit_s = limit.to_string();
    let body = vigilrec_net::form_encode(&[
        ("offset", offset_s.as_str()),
        ("limit", limit_s.as_str()),
        ("orderBy", order_by),
        ("adultShowYN", "Y"),
        ("onlyNewBj", only_new_bj),
        ("onlyRealTimeYN", only_real_time),
    ]);
    // 排障：看程序实际带的头（只打键名，不打值），并与响应里的 loginInfo 对照。
    let header_names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    tracing::info!(
        cookie_has_sess,
        headers = %header_names.join(","),
        "pandatv 列表请求头"
    );
    let resp = http
        .post(&format!("{API}/v1/live/index"), &headers, body)
        .await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "pandatv 列表 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "pandatv 列表 HTTP {}",
            resp.status
        )));
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("pandatv 列表解析失败: {e}")))?;
    // 首拉是否被服务端认可会话，直接看这一行：Cookie 有没有带 sessKey、
    // 服务端回的 loginInfo 是什么。排障时不需要猜。
    tracing::info!(
        cookie_has_sess,
        resp_is_login = ?j
            .pointer("/loginInfo/userInfo/isLogin")
            .and_then(|v| v.as_bool()),
        total = ?j.pointer("/page/total").and_then(|v| v.as_i64()),
        "pandatv 列表请求"
    );
    Ok(j)
}

/// 列表响应自带的登录态：`Some(true/false)` = 服务端明确判定；
/// `None` = 该次响应没带 `loginInfo`（**不能当作未登录**，否则会把
/// 正常的登录口径列表误判成匿名并触发多余重登）。
fn list_login_state(j: &serde_json::Value) -> Option<bool> {
    j.pointer("/loginInfo/userInfo/isLogin")
        .and_then(|v| v.as_bool())
}

async fn fetch_all_rooms(ctx: &AdapterCtx, tab: &str) -> Result<Vec<RoomSummary>, SourceError> {
    // 非法 tab 不进缓存路径（缓存只存成功结果，错误会在校验处直接返回）。
    if order_params(tab).is_none() {
        return Err(SourceError::Unsupported(format!(
            "未知 pandatv 分类: {tab}"
        )));
    }
    list_cache()
        .get_or_load(tab, || fetch_all_rooms_uncached(ctx, tab))
        .await
}

/// 不带缓存的全量拉取（统一缓存的回源实现）。
async fn fetch_all_rooms_uncached(
    ctx: &AdapterCtx,
    tab: &str,
) -> Result<Vec<RoomSummary>, SourceError> {
    let (order_by, only_new_bj, only_real_time) = order_params(tab)
        .ok_or_else(|| SourceError::Unsupported(format!("未知 pandatv 分类: {tab}")))?;
    // 回源前先确认会话有效：pandalive 的 `sessKey` 会被服务端回收（闲置几
    // 十分钟即失效），拿失效会话拉列表，服务端只回匿名口径（`isLogin=false`、
    // 零 19+）。`login_state` 内部带重登自愈，这样**首拉**就是登录口径，
    // 不需要等拉完发现匿名再重拉。命中缓存时不会走到这里，开销只在回源一轮。
    if needs_login(ctx) {
        let _ = login_state(ctx).await;
    }
    let base = host(ctx);
    let mut out = Vec::new();
    let mut cur = 0u32;
    let mut pages = 0u32;
    // 服务端对列表是否带登录态只体现在响应自身：匿名口径 total≈94 且全无
    // 19+，登录口径 total≈155（约 1/3 是 19+）。`loginInfo` 缺失时**不能**
    // 当作未登录（实测登录口径响应也不一定带该字段），只有服务端明确回
    // `isLogin=false` 才说明会话被踢，这时才清会话重登一次并重拉（兜底，
    // 前置检查已覆盖绝大多数情况）。
    let mut healed = false;
    // 上游单页上限 60；全站约 280 条（`/v1/live/index` 实测），上限 12 页
    // 防止异常上游死循环。
    while pages < 12 {
        let j = fetch_live_page(ctx, order_by, only_new_bj, only_real_time, cur, 60).await?;
        if list_login_state(&j) == Some(false) && !healed && needs_login(ctx) {
            healed = true;
            tracing::info!("pandatv 列表被服务端明确判未登录，重登后重拉");
            match force_login(ctx).await {
                Ok(_) => {
                    out.clear();
                    cur = 0;
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "pandatv 列表自愈重登失败，按匿名列表继续");
                }
            }
        }
        pages += 1;
        let (rooms, t) = parse_live_list(&j, &base);
        if rooms.is_empty() {
            break;
        }
        let n = rooms.len() as u32;
        out.extend(rooms);
        cur += n;
        if cur >= t as u32 {
            break;
        }
    }
    // 观看量排序：服务端 `orderBy=user` 会把前 2 条**置顶推广位**固定在头部
    // （实测置顶位人数远低于后面的房间，例如 128 排在 592 前面）。要严格按
    // 观看人数排，必须在全量拉取后本地重排，再交给分页切片，这样跨页也正确。
    if tab == "viewcount" || tab.ends_with(":viewcount") {
        out.sort_by_key(|r| std::cmp::Reverse(r.viewers));
    }
    // 列表口径留痕：登录态生效时才有 19+ 房间（匿名口径一条都没有），
    // 排障时看这一行就能判断列表请求到底带没带上有效会话。
    tracing::info!(
        tab,
        total = out.len(),
        adult = out.iter().filter(|r| r.adult).count(),
        "pandatv 在线列表"
    );
    Ok(out)
}

impl PandaTv {
    /// 在线房间列表（服务端筛选/排序后分页）。
    ///
    /// `tab` 支持 `筛选:排序` 复合值（如 `realtime:viewcount`）：
    /// 筛选 `all`（全集）/ `realtime`（无时差子集）/ `newbj`（新主播子集），
    /// 排序 `new`（开播时间降序）/ `viewcount`（观看人数降序，服务端有置顶位，
    /// 本地重排纠正）。`adt`/`fan` 在成人认证账号下实测只有
    /// 3 条 / 0 条，做成下拉会出现「房间完全不全」，故不设。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if order_params(&tab).is_none() {
            return Err(SourceError::Unsupported(format!(
                "未知 pandatv 分类: {tab}（可用: all/realtime/newbj/hot/new/viewcount）"
            )));
        }
        let all = fetch_all_rooms(ctx, &tab).await?;
        let total = all.len() as u64;
        let start = (offset as usize).min(all.len());
        let end = start.saturating_add(limit as usize).min(all.len());
        Ok((all[start..end].to_vec(), total))
    }
}

#[async_trait]
impl SourceAdapter for PandaTv {
    fn name(&self) -> &'static str {
        "pandatv"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("pandalive.co.kr")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let (id, pwd) = room_id(room.url)?;
        // `live/play` 的 `Referer` 用房间页（对齐 streamlink `pandalive.py`）。
        let page = format!("{}/play/{id}", host(ctx));
        let info = post_form_app(
            ctx,
            &format!("{API}/v1/member/bj"),
            None,
            &[("userId", &id), ("info", "media fanGrade")],
        )
        .await?;
        if info.status == 403 {
            let mut flags = ProbeFlags::NONE;
            flags.insert(ProbeFlags::RESTRICTED);
            return Ok(Probe {
                status: LiveStatus::Restricted,
                raw_status: Some("403".into()),
                flags,
                title: String::new(),
                streamer: id,
                cover: None,
                opaque: None,
            });
        }
        if info.status == 429 {
            return Ok(Probe::offline(id, LiveStatus::RateLimited));
        }
        if !(200..300).contains(&info.status) {
            return Ok(Probe::offline(id, LiveStatus::Unknown));
        }
        let info_json: serde_json::Value = match serde_json::from_slice(&info.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "pandatv member/bj 解析失败，落 unknown");
                return Ok(Probe::offline(id, LiveStatus::Unknown));
            }
        };
        let Some(bj) = info_json.get("bjInfo") else {
            // 精确业务失败：`{"result":false,"message":"유저 정보가 없습니다."}`。
            // 别的失败（无 result 字段）仍落 unknown，避免网络抽风误删房间。
            let status = if info_json.get("result").and_then(|v| v.as_bool()) == Some(false) {
                LiveStatus::NotFound
            } else {
                LiveStatus::Unknown
            };
            return Ok(Probe::offline(id, status));
        };
        let nick = bj
            .get("nick")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let Some(bj_media) = info_json.get("media") else {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        };
        // `category="adt"` 是平台在主播下播后挂的广告/推广流（实测 `isLive=true`、
        // `title` 带 `[홍보]`、`promotionYN="Y"`，画面是广告轮播）：不能当在播录，
        // 判 Offline；主播重开播后 category 变回 `ind` 等正常分类会自动恢复。
        if bj_media.get("category").and_then(|v| v.as_str()) == Some("adt") {
            return Ok(Probe::offline(
                if nick.is_empty() { id } else { nick },
                LiveStatus::Offline,
            ));
        }

        let play = post_form_app(
            ctx,
            &format!("{API}/v1/live/play"),
            Some(&page),
            &[
                ("action", "watch"),
                ("userId", &id),
                ("password", &pwd),
                ("shareLinkType", ""),
            ],
        )
        .await?;
        if play.status == 403 || String::from_utf8_lossy(&play.body).contains("403: Forbidden") {
            let mut flags = ProbeFlags::NONE;
            flags.insert(ProbeFlags::RESTRICTED);
            return Ok(Probe {
                status: LiveStatus::Restricted,
                raw_status: Some("403".into()),
                flags,
                title: String::new(),
                streamer: if nick.is_empty() { id } else { nick },
                cover: None,
                opaque: None,
            });
        }
        if play.status == 429 {
            return Ok(Probe::offline(
                if nick.is_empty() { id } else { nick },
                LiveStatus::RateLimited,
            ));
        }
        // `live/play` 的业务错误统一走 400，必须解析响应体而不是按状态码丢弃。
        if !(200..300).contains(&play.status) && play.status != 400 {
            return Ok(Probe::offline(id, LiveStatus::Unknown));
        }
        let play_json: serde_json::Value = match serde_json::from_slice(&play.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "pandatv live/play 解析失败，落 unknown");
                return Ok(Probe::offline(id, LiveStatus::Unknown));
            }
        };
        // `errorData: null` 是「没有错误」的常见写法：不能当出错处理（会误判 Unknown，
        // 把在线房间标成未知），要落空对象以外才进入错误分支。
        if let Some(err) = play_json.get("errorData").filter(|v| !v.is_null()) {
            let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("");
            // `needLogin` 说明会话过期：清掉缓存，下一轮用 username/password 重登。
            // `needAdult` 是账号未成人认证，重登也没用，不能清（否则每轮都打登录）。
            if code == "needLogin" {
                *session_cell().lock().await = None;
            }
            let status = status_for_error(code).unwrap_or(LiveStatus::Unknown);
            // 扣币房细分：`needCoinPurchase` 是积分观看，`needUnlimitItem` 是门票道具
            // （同 fc2 `login_only>0` 的 POINT 口径）。
            let mut flags = ProbeFlags::NONE;
            if code == "needCoinPurchase" {
                flags.insert(ProbeFlags::POINT);
            }
            return Ok(Probe {
                status,
                raw_status: Some(code.to_string()),
                flags,
                title: String::new(),
                streamer: if nick.is_empty() { id } else { nick },
                cover: None,
                opaque: None,
            });
        }
        // `result:false` 且没有 errorData：streamlink 直接当失败（log.error(message)），
        // 不是「下播」。判 Offline 会把接口偶发失败(限流等)的在线房误标下播。
        if play_json.get("result").and_then(|v| v.as_bool()) == Some(false) {
            tracing::debug!(
                message = %play_json.get("message").and_then(|v| v.as_str()).unwrap_or(""),
                "pandatv live/play result=false，判 unknown 不判下播"
            );
            return Ok(Probe::offline(id, LiveStatus::Unknown));
        }
        // 没有 `media` 就是没流：streamlink 只认 `media`（`result`/`media` 缺失即放弃），
        // streamget 也只用 `member/bj` 的 `media` 键。多半是两次请求间隙刚下播。
        let Some(media) = play_json.get("media") else {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        };
        if media.get("isLive").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        }
        if media.get("isPw").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(Probe::offline(id, LiveStatus::Private));
        }
        // 下播后平台挂广告流（`category="adt"`）时 `live/play` 仍可能 `isLive=true`。
        if media.get("category").and_then(|v| v.as_str()) == Some("adt") {
            return Ok(Probe::offline(
                if nick.is_empty() { id } else { nick },
                LiveStatus::Offline,
            ));
        }
        // `media` 在但三级清单全空 = 平台报在播却给不出地址（在线·停流）。
        let url = pick_hls(&play_json).unwrap_or_default().to_string();
        if url.is_empty() {
            return Ok(Probe::offline(id, LiveStatus::Stalled));
        }
        // 记录轻量刷新凭据：断流时凭 mediaCode + chatServer.token/t 直接换址，
        // 省掉一次完整 probe（见 `SourceAdapter::refresh_stream`）。
        if let Some(cs) = play_json.get("chatServer") {
            let token = cs.get("token").and_then(|v| v.as_str()).unwrap_or_default();
            let t = crate::jsonx::as_i64(cs.get("t")).unwrap_or(0);
            let media_code = media
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !token.is_empty() && !media_code.is_empty() && t > 0 {
                let mut map = media_sessions().lock().await;
                // 惰性清理：房间被删/换场后旧条目会永远留着，顺手按 TTL 清掉。
                map.retain(|_, s| s.at.elapsed() <= MEDIA_SESSION_TTL);
                map.insert(
                    id.clone(),
                    MediaSession {
                        media_code: media_code.to_string(),
                        token: token.to_string(),
                        t,
                        at: vigilrec_config::clock::mono(),
                    },
                );
            }
        }
        let title = media
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let streamer = media
            .get("userNick")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if nick.is_empty() {
                    id.clone()
                } else {
                    nick.clone()
                }
            });
        let cover = media
            .get("ivsThumbnail")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        // 场次 id：`media.code` 形如 `26671737_2026121342296f9adbbb0f9a`
        // （用户 idx + 场次日期时间 + hash），主播换场必变。装配层把它写进
        // `opaque.room_id`，断流重解析时据此判 `RoomChanged`，结束旧场次而不是
        // 把新场次接到同一个文件里。
        let media_code = media
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some("media".into()),
            flags: ProbeFlags::NONE,
            title,
            streamer,
            cover,
            opaque: Some(ProbeData(serde_json::json!({
                "url": url,
                "user_id": id,
                "room_id": media_code,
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
            .ok_or_else(|| SourceError::Upstream("pandatv probe 缺少 opaque".into()))?;
        let url = data
            .0
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if url.is_empty() {
            return Err(SourceError::Unknown("pandatv 无播放地址".into()));
        }
        let host = host(ctx);
        let user_id = data
            .0
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let referer = if user_id.is_empty() {
            format!("{host}/")
        } else {
            format!("{host}/play/{user_id}")
        };
        Ok(StreamPlan::Hls(HlsPlan {
            single_connection: false,
            url: url.to_string(),
            alternates: Vec::new(),
            headers: vec![("referer".into(), referer), ("origin".into(), host)],
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: variant_policy(ctx),
        }))
    }

    /// 断流轻量换址：凭 `live/play` 缓存的 `mediaCode + chatServer.token/t`
    /// 打 `POST v1/live/url`（实测 200 且返回同结构 `PlayList.hls[0].url`），
    /// 省掉一次 `probe`（`member/bj` + `live/play` 两请求）。
    ///
    /// 无缓存 / 过期 / 换址失败一律返回 `None`，由调用方回退慢路径——绝不
    /// 拿旧地址冒充成功。
    async fn refresh_stream(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Option<StreamPlan> {
        let (id, _pwd) = room_id(room.url).ok()?;
        let sess = {
            let map = media_sessions().lock().await;
            let s = map.get(&id)?;
            if s.at.elapsed() > MEDIA_SESSION_TTL {
                return None;
            }
            s.clone()
        };
        let page = format!("{}/play/{id}", host(ctx));
        let t = sess.t.to_string();
        let resp = post_form_app(
            ctx,
            &format!("{API}/v1/live/url"),
            Some(&page),
            &[
                ("mediaCode", &sess.media_code),
                ("token", &sess.token),
                ("t", &t),
            ],
        )
        .await
        .ok()?;
        if !(200..300).contains(&resp.status) {
            // 常态回退（凭据过期/换场）：调用方会用完整 probe 兜底，这里是
            // 每次预热都可能命中的路径，用 debug 留痕而不是刷 warn。
            tracing::debug!(status = resp.status, "pandatv 轻量换址非 2xx，回退慢路径");
            return None;
        }
        let j: serde_json::Value = serde_json::from_slice(&resp.body).ok()?;
        let url = j
            .pointer("/PlayList/hls/0/url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        tracing::debug!(room = %id, "pandatv 轻量刷新清单地址成功");
        Some(StreamPlan::Hls(HlsPlan {
            single_connection: false,
            url: url.to_string(),
            alternates: Vec::new(),
            headers: vec![("referer".into(), page), ("origin".into(), host(ctx))],
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: variant_policy(ctx),
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_room_id_and_password() {
        assert_eq!(room_id("alice").unwrap(), ("alice".into(), "".into()));
        assert_eq!(
            room_id("https://www.pandalive.co.kr/play/bebenim").unwrap(),
            ("bebenim".into(), "".into())
        );
        assert_eq!(
            room_id("https://m.pandalive.co.kr/play/bebenim?pwd=1234").unwrap(),
            ("bebenim".into(), "1234".into())
        );
        assert_eq!(
            room_id("https://www.pandalive.co.kr/live/play/bebenim/").unwrap(),
            ("bebenim".into(), "".into())
        );
        // 语言前缀子域（streamlink `pandalive.py` 的 `(?:\w+\.)?pandalive\.co\.kr/(?:\w+/)?play/`）。
        assert_eq!(
            room_id("https://w2.pandalive.co.kr/en/play/bebenim").unwrap(),
            ("bebenim".into(), "".into())
        );
        assert!(room_id("").is_err());
    }

    #[test]
    fn maps_known_error_codes() {
        assert_eq!(status_for_error("castEnd"), Some(LiveStatus::Offline));
        assert_eq!(
            status_for_error("needAdult"),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(
            status_for_error("needLogin"),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(status_for_error("needPw"), Some(LiveStatus::Private));
        assert_eq!(status_for_error("wrongPw"), Some(LiveStatus::Private));
        // 付费场不是私密：yt-dlp 把它们当两个独立的「需要付费」错误；
        // 扣币房与 FC2 统一用 Point（积分），道具门票用 Ticket。
        assert_eq!(
            status_for_error("needCoinPurchase"),
            Some(LiveStatus::Point)
        );
        assert_eq!(
            status_for_error("needUnlimitItem"),
            Some(LiveStatus::Ticket)
        );
        assert_eq!(status_for_error("block"), Some(LiveStatus::Restricted));
        assert_eq!(status_for_error("other"), None);
    }

    #[test]
    fn picks_hls_with_fallback() {
        let j = serde_json::json!({
            "PlayList": {
                "hls2": [{ "url": "https://cdn.example/master.m3u8" }]
            }
        });
        assert_eq!(pick_hls(&j), Some("https://cdn.example/master.m3u8"));
        assert_eq!(pick_hls(&serde_json::json!({})), None);
    }

    #[test]
    fn detects_sess_key() {
        assert!(has_sess_key("sessKey=abc; lang=ko"));
        assert!(has_sess_key("lang=ko; sessKey=abc"));
        assert!(!has_sess_key("lang=ko; other=1"));
        assert!(!has_sess_key("sessKey="));
        assert!(!has_sess_key(""));
    }

    #[test]
    fn parses_live_list() {
        let j = serde_json::json!({
            "list": [
                {
                    "userId": "bebenim",
                    "userNick": "릴리",
                    "title": "test",
                    "thumbUrl": "https://cdn.example/t.jpg",
                    "user": 12,
                    "isPw": true,
                    "isLive": true,
                    "isAdult": true,
                    "promotionYN": "Y",
                    "newBjYN": "Y",
                    "type": "free"
                },
                {
                    "userId": "fanonly",
                    "userNick": "팬방",
                    "title": "fan room",
                    "user": 3,
                    "isLive": true,
                    "type": "fan"
                },
                {
                    "userId": "adroom",
                    "userNick": "광고",
                    "title": "[홍보] ad",
                    "user": 9,
                    "isLive": true,
                    "isAdult": false,
                    "category": "adt",
                    "promotionYN": "Y"
                }
            ],
            "page": { "total": 319 }
        });
        let (rooms, total) = parse_live_list(&j, "https://www.pandalive.co.kr");
        assert_eq!(total, 319);
        assert_eq!(rooms.len(), 2);
        // 广告/推广流（category="adt"）不进列表。
        assert!(rooms.iter().all(|r| r.id != "adroom"));
        assert_eq!(rooms[0].url, "https://www.pandalive.co.kr/play/bebenim");
        assert_eq!(rooms[0].status, "private");
        assert_eq!(rooms[0].viewers, 12);
        // 19+ 与置顶推广位都按上游明确字段解析。
        assert!(rooms[0].adult);
        assert!(rooms[0].promoted);
        assert!(!rooms[1].adult);
        assert!(!rooms[1].promoted);
        // 缺封面时回退昵称/ID，不能是空串。
        assert_eq!(rooms[1].name, "팬방");
    }

    #[test]
    fn splits_merged_set_cookie() {
        // 库把多条 Set-Cookie 合并成一个 header 值时的拆法。
        let merged = "sessKey=abc; Path=/, partner=1; Path=/, userLoginIdx=9; Path=/";
        let parts = split_set_cookie(merged);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].trim(), "sessKey=abc; Path=/");
        assert_eq!(parts[1].trim(), "partner=1; Path=/");
        // `Expires` 里的日期逗号不能被当成新 cookie 的边界。
        let with_expires =
            "sessKey=abc; Expires=Wed, 21 Oct 2015 07:28:00 GMT; Path=/, partner=2; Path=/";
        let parts = split_set_cookie(with_expires);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].contains("Expires=Wed, 21 Oct 2015"));
        // 单条时原样返回。
        assert_eq!(split_set_cookie("sessKey=abc; Path=/").len(), 1);
    }

    #[test]
    fn maps_tabs_to_server_ordering() {
        // 逐字对齐 APK `LiveOrderType.key`；`viewcount` 因服务端忽略该 key、
        // 实际按观众数排序的取值是 `user`，单独映射。
        assert_eq!(order_params("all"), Some(("hot", "N", "N")));
        assert_eq!(order_params("realtime"), Some(("realtime", "N", "Y")));
        assert_eq!(order_params("newbj"), Some(("newbj", "Y", "N")));
        assert_eq!(order_params("hot"), Some(("hot", "N", "N")));
        assert_eq!(order_params("new"), Some(("new", "N", "N")));
        assert_eq!(order_params("viewcount"), Some(("user", "N", "N")));
        // 旧的子集口径已废弃：`adt`/`fan` 不再是合法 tab。
        assert_eq!(order_params("adt"), None);
        assert_eq!(order_params("fan"), None);
    }

    #[test]
    fn maps_composite_filter_sort_tab() {
        // 筛选:排序 复合值：筛选决定 onlyNewBj/onlyRealTimeYN，排序覆盖 orderBy。
        assert_eq!(order_params("realtime:viewcount"), Some(("user", "N", "Y")));
        assert_eq!(order_params("newbj:new"), Some(("new", "Y", "N")));
        assert_eq!(order_params("all:viewcount"), Some(("user", "N", "N")));
        // 非法排序段必须整体拒绝，不能静默回退成筛选默认序。
        assert_eq!(order_params("all:bogus"), None);
        assert_eq!(order_params("bogus:new"), None);
    }
}
