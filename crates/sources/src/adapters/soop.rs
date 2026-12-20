//! SOOP（ex-AfreecaTV，`sooplive.com`）适配器。
//!
//! 主参考：`refs/SODALive-Monitor/src/main/services/soop.ts`（2026-09 实测抓包），
//! 规范见 `docs/04` §4「SOOP 取流链」。与其它 HLS 平台的最大差异：**没有
//! master 清单**，每个清晰度都是独立 m3u8，档位必须在适配器层选定后逐档取
//! 凭证。五步链（匿名可看公开房）：
//!
//! 1. `GET https://play.sooplive.com/<频道>` → `window.nBroadNo`（数字=在播 /
//!    `null`=明确下播 / 缺失=未知，回退路径场次号 `/channel/<bno>`）
//! 2. `POST https://live.sooplive.com/afreeca/player_live_api.php`（`type=live`）
//!    → `CHANNEL{RESULT, BNO, BJNICK, TITLE, RMD, CDN, BPWD, VIEWPRESET[]}`
//! 3. 同端点 `type=aid` + `quality=<preset.name>` → `AID`（每清晰度一发）
//! 4. `GET <RMD>/broad_stream_assign.html?return_type=<CDN>&broad_key=<bno>-common-<quality>-hls`
//!    → `{view_url}`（CDN 值需加 `_pc_web` 后缀）
//! 5. `view_url + ?aid=<aid>` = 最终 HLS 清单（单清晰度）
//!
//! `RESULT`：1=OK / -6=登录失效 / 0=空（下播竞态）/ -2=block；HTTP 515 是
//! 网关「没登录」回执。aid 同场长效（实测 110 分钟仍 200 且免头），断流轻量
//! 刷新重打 aid + assign 两发。账密登录走 **APK 原生** `auth.m.sooplive.com
//! /api/login`（docs/04 SOOP 账号侧）：19+/限区/密码房自动带会话；配置
//! `cookie` 优先于登录缓存。

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::RoomSummary;
use crate::error::SourceError;
use crate::types::{
    Headers, HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef,
    StreamPlan, VariantPolicy,
};

/// SOOP 适配器。
pub struct Soop;

/// 出厂入口域名（`platforms_cfg.soop.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://play.sooplive.com";
/// 取流接口域（参考实现写死，不随入口域名变化）。
const CHANNEL_API: &str = "https://live.sooplive.com/afreeca/player_live_api.php";
/// APK 原生账密登录端点（`POST` 表单 `user_id/password/device_name`，密码明文
/// 无哈希；反编译 `refs` jz0/u5g，2026-12-13 实测 `result:1` + 会话 `Set-Cookie`）。
const LOGIN_API: &str = "https://auth.m.sooplive.com/api/login";
/// APK 登录 `device_name`（任意串，仅作会话标识）。
const DEVICE_NAME: &str = "VigilRec";
/// APK 端 UA（移动接口基线；登录/取流用，Web 五步链仍用 `WEB_UA`）。
const APK_UA: &str = "SOOP/8.36.2 (Android)";
/// 登录态官方复检端点（`CHANNEL.LOGIN_ID` 非空 = 已登录）。
const AUTH_CHECK_API: &str = "https://afevent2.sooplive.com/api/get_private_info.php";
/// APK 分类大类列表（4 个 subTheme：all/game/bora/sports），完全由接口下发。
const CATEGORY_THEME_API: &str = "https://api.m.sooplive.com/broad/category/a/all";
/// 某大类下的小类分组（`/broad/category/a/{sub_theme_id}`）。
const CATEGORY_SECTION_API: &str = "https://api.m.sooplive.com/broad/category/a";
/// 按分类拉在线房间的搜索接口（`categoryContentsList`）。
const SCH_CATEGORY_API: &str = "https://sch.sooplive.com/api.php";
/// APK 首页/分类接口：`POST <该地址>` 按分类拉房间（成人走同一接口）。
/// 表单 `category_no` 必填，`sub_theme_id`/`group_id` 必须与该分类在树里的归属
/// 一起传；只传 `category_no` 时服务端会静默返回首页推荐流（分类混杂）。固定 20 条/页。
const BROAD_A_API: &str = "https://api.m.sooplive.com/broad/a/all";
/// 成人叶子分类号（三棵大类树各引用一次 `group_id="adult"`）。
const SOOP_ADULT_CATE: &str = "00300000";
/// 页面 Origin（请求头基线，对齐 refs `baseHeaders`）。
const ORIGIN: &str = "https://play.sooplive.com";
/// 站点 UA（refs `util.ts` 的常量，桌面 Chrome 口径）。
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

const RESULT_OK: i64 = 1;
const RESULT_LOGIN: i64 = -6;
const RESULT_EMPTY: i64 = 0;
const RESULT_BLOCK: i64 = -2;

/// 会话池（`data/secrets/soop/<账号>.json`，0600 原子写）。
///
/// **会话必须跨进程存活**：早前只放进程内 `OnceLock`，daemon 一重启会话就没了，
/// 首轮探测要么匿名（成人房恒 `-6`）、要么临时登录撞上上游抖动（CloudFront 单
/// 边缘 `Connection refused`/超时），表现为「成人房能加不能录」。这里复用
/// [`vigilrec_net::TokenManager`]：懒加载磁盘、跨登录 await 单飞（并发探测只登
/// 一次）、最小刷新窗口与失败退避一体。
///
/// 优先级对齐 pandatv：配置 `cookie` > 本池（磁盘/内存） > 配置账密自动登录。
static SOOP_SESSIONS: OnceLock<vigilrec_net::TokenManager> = OnceLock::new();

fn sessions() -> &'static vigilrec_net::TokenManager {
    SOOP_SESSIONS.get_or_init(|| {
        vigilrec_net::TokenManager::new("data/secrets/soop")
            .with_timing(SESSION_MIN_REFRESH_MS, SESSION_FAIL_BACKOFF_MS)
    })
}

/// 登录成功后最小复用窗口：窗口内不重复打登录接口（避开会员站风控）。
const SESSION_MIN_REFRESH_MS: i64 = 60_000;
/// 登录失败退避：退避期内不再砸登录接口，下一次请求自然重试（上游抖动常在
/// 十几秒内恢复）。
const SESSION_FAIL_BACKOFF_MS: i64 = 15_000;
/// 服务端判会话失效（`-6`/515）后的作废重登冷却：并发多房间只作废一次。
const HEAL_MIN_INTERVAL_MS: i64 = 30_000;

/// 上次自愈重登的时间戳（毫秒）。
static LAST_HEAL_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// `VIEWPRESET` 一项（`label_resolution` 是短边高度，`bps` 单位 kbps）。
#[derive(Clone, Debug)]
struct Preset {
    label: String,
    name: String,
    height: u32,
    bps: u64,
}

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 配置导入的整段 Cookie（19+/限区/密码房需要；公开房不需要）。
fn cookie(ctx: &AdapterCtx) -> Option<String> {
    let c = ctx.platform_cfg()?.cookie.trim().to_string();
    (!c.is_empty()).then_some(c)
}

/// 拆一个 `Set-Cookie` header 值里的多条 cookie。
///
/// HTTP 库把同名的多个 `Set-Cookie` 合并成一个 header 值用 `", "` 连接；
/// 按「逗号后紧跟 `name=`」的形态切分，`Expires=Wed, 21 Oct 2015 07:28:00 GMT`
/// 这种日期续行逗号后首 token 无 `=`，不会误切（同 pandatv）。
fn split_set_cookie(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, _) in v.match_indices(',') {
        let rest = &v[i + 1..];
        let head = rest.split([';', ' ']).next().unwrap_or("");
        if head.contains('=') && !head.starts_with('=') {
            out.push(v[start..i].trim());
            start = i + 1;
        }
    }
    out.push(v[start..].trim());
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

/// 用账密打 APK `auth.m /api/login` 登录一次，返回拼好的 Cookie 头。
///
/// 报文对齐反编译 `refs`（jz0 接口 + u5g 调用，密码明文无哈希）：
/// 表单 `user_id/password/device_name`；成功 `result:1` + 会话 `Set-Cookie`
/// （isBbs/RDB/BbsTicket/UserTicket/AuthTicket）。2026-12-13 实测：该会话
/// Cookie 对 Web `get_private_info.php` 复检同样有效（`IS_LOGIN:1`），故
/// `login_state_once` 无需更换端点。
async fn login(ctx: &AdapterCtx, username: &str, password: &str) -> Result<String, SourceError> {
    let form: Vec<(&str, &str)> = vec![
        ("user_id", username),
        ("password", password),
        ("device_name", DEVICE_NAME),
    ];
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let headers = vec![
        ("user-agent".into(), APK_UA.into()),
        ("accept".into(), "application/json".into()),
        (
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
    ];
    let body = vigilrec_net::form_encode(&form);
    // 传输层抖动（CloudFront 单边缘 Connection refused / connect timeout，实测
    // 几分钟内会自愈）不该让会话缺席：重试两次再放弃。业务拒绝（HTTP 200 但
    // `result != 1`）不在此列，直接透传。
    let mut attempt = 0u32;
    let resp = loop {
        match http.post(LOGIN_API, &headers, body.clone()).await {
            Ok(r) => break r,
            Err(e) if attempt < 2 => {
                attempt += 1;
                tracing::warn!(error = %e, attempt, "soop 登录请求失败，退避重试");
                let wait = if attempt == 1 { 400 } else { 1200 };
                tokio::time::sleep(Duration::from_millis(wait)).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "soop 登录 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Auth(format!("soop 登录 HTTP {}", resp.status)));
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Auth(format!("soop 登录响应非 JSON: {e}")))?;
    let result = j.get("result").and_then(|v| v.as_i64()).unwrap_or(0);
    // `second_login_key` 非空 => 账号开启了两步验证；APK 第二步走 `api/login2`，
    // 本轮只做「账号密码」这一小步，遇到 2FA 明确报错而不是假装成功。
    let second_key = j
        .get("data")
        .and_then(|d| d.get("second_login_key"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if result != RESULT_OK {
        // APK 登录业务码（实测）：`1`=成功；其余为账号/密码错误或海外 IP
        // 保护，服务端 `data.message` 带人读文案，直接透传给前端 toast。
        let msg = j
            .get("data")
            .and_then(|d| d.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let detail = if msg.is_empty() {
            format!("result={result}")
        } else {
            format!("result={result} {msg}")
        };
        return Err(SourceError::Auth(format!("soop 登录被拒（{detail}）")));
    }
    if !second_key.is_empty() {
        return Err(SourceError::Auth(
            "soop 账号开启了两步验证（2FA），暂不支持；请在账号设置关闭后用账号密码登录".into(),
        ));
    }
    // 多个 Set-Cookie 逐条取 `k=v` 拼成 Cookie 头；只记键名不记值（凭据）。
    let mut jar = Vec::new();
    for (k, v) in &resp.headers {
        if !k.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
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
        return Err(SourceError::Auth("soop 登录未返回 Cookie".into()));
    }
    let keys: Vec<&str> = jar
        .iter()
        .filter_map(|c| c.split_once('=').map(|(k, _)| k))
        .collect();
    tracing::info!(cookie_keys = %keys.join(","), jar_len = jar.len(), "soop 登录响应");
    Ok(jar.join("; "))
}

/// 登录态两态+网络位（`get_private_info.php`，判据 `LOGIN_ID` 非空）。
///
/// `net_fail` = 请求本身失败（网络/风控/非 JSON），**不得据此判死会话**。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoginState {
    /// 服务端明确已登录。
    pub is_login: bool,
    /// 登录账号（空串=未登录）。
    pub login_id: String,
    /// 昵称。
    pub nick: String,
    /// 请求本身失败。`net_fail ≠ 未登录`，不清登录缓存。
    pub net_fail: bool,
}

/// 单次登录态查询：`GET get_private_info.php`（用给定会话 Cookie）。
async fn login_state_with(ctx: &AdapterCtx, cookie: &str) -> LoginState {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = soop_headers(ctx, None);
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
    headers.push(("cookie".into(), cookie.to_string()));
    let resp = match http.get(AUTH_CHECK_API, &headers).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "soop 登录态查询请求失败");
            return LoginState {
                is_login: false,
                login_id: String::new(),
                nick: String::new(),
                net_fail: true,
            };
        }
    };
    if !(200..300).contains(&resp.status) {
        tracing::warn!(status = resp.status, "soop 登录态查询非 2xx");
        return LoginState {
            is_login: false,
            login_id: String::new(),
            nick: String::new(),
            net_fail: true,
        };
    }
    let j: serde_json::Value = match serde_json::from_slice(&resp.body) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(error = %e, "soop 登录态响应解析失败，按核对失败处理");
            return LoginState {
                is_login: false,
                login_id: String::new(),
                nick: String::new(),
                net_fail: true,
            };
        }
    };
    let ch = j.get("CHANNEL");
    let login_id = ch
        .and_then(|c| c.get("LOGIN_ID"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    LoginState {
        is_login: !login_id.is_empty(),
        login_id,
        nick: ch
            .and_then(|c| c.get("LOGIN_NICK"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        net_fail: false,
    }
}

/// 单次登录态查询（当前会话）。
async fn login_state_once(ctx: &AdapterCtx) -> LoginState {
    let Some(cookie) = session_cookie(ctx).await else {
        return LoginState {
            is_login: false,
            login_id: String::new(),
            nick: String::new(),
            net_fail: false,
        };
    };
    login_state_with(ctx, &cookie).await
}

/// 登录态查询（含会话自愈，语义对齐 pandatv）。
///
/// 自愈条件严格对齐三态：
/// - `net_fail=true` → 不动会话原样返回；
/// - 配置导入的 Cookie → 不动（可能是用户刻意准备的另一台设备会话）；
/// - 池里从来没会话（纯匿名）→ 不自愈，避免把「没登录过」打成重登循环。
pub async fn login_state(ctx: &AdapterCtx) -> LoginState {
    let had_cache = match login_account(ctx) {
        Some(account) => sessions().peek(&account).await.is_some(),
        None => false,
    };
    let st = login_state_once(ctx).await;
    if st.is_login || st.net_fail || !had_cache {
        return st;
    }
    if relogin_heal(ctx).await {
        return login_state_once(ctx).await;
    }
    st
}

/// 强制重新登录：忽略会话池，用配置账密重打 APK `auth.m /api/login`；
/// 成功后先官方复检（`get_private_info`：平台偶发 `result:1` 却不给可用会话）
/// 再落池（内存 + 磁盘）。
pub async fn force_login(ctx: &AdapterCtx) -> Result<LoginState, SourceError> {
    let pc = ctx
        .platform_cfg()
        .ok_or_else(|| SourceError::Auth("soop 未配置平台".into()))?;
    let account = pc.username.trim();
    if account.is_empty() || pc.password.is_empty() {
        return Err(SourceError::Auth("soop 未配置账号或密码".into()));
    }
    let cookie = login(ctx, account, &pc.password).await?;
    // 复检：登录接口说成功，官方登录态却说没登录 —— 落盘只会骗前端。
    let st = login_state_with(ctx, &cookie).await;
    if !st.is_login && !st.net_fail {
        // 服务端明确说未登录 = 会话没落地，不保留这份假会话。
        sessions().invalidate(account).await;
        return Err(SourceError::Auth(
            "soop 登录接口成功但会话未生效（复检 LOGIN_ID 为空）".into(),
        ));
    }
    sessions()
        .store(account, vigilrec_net::TokenRecord::new(cookie, 0))
        .await;
    Ok(st)
}

/// 可自动登录的账号（配置了 `cookie` 或账密不全时返回 `None`）。
///
/// 配置 Cookie 代表用户刻意准备的会话，不参与自动登录与自愈覆盖。
fn login_account(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    if !pc.cookie.trim().is_empty() {
        return None;
    }
    let account = pc.username.trim();
    if account.is_empty() || pc.password.is_empty() {
        return None;
    }
    Some(account.to_string())
}

/// -6 / 515 自愈：作废当前会话（含磁盘），冷却窗口内只作废一次。
///
/// 返回 `true` = 可以重发请求（[`session_cookie`] 会重登或等待正在进行的登录）。
/// **不再要求「池里已有会话」**：成人房在匿名态被拒就是典型的「池里为空」，
/// 早前这条前置条件让它永远进不了重登，正是「成人房能加不能录」的直接原因。
async fn relogin_heal(ctx: &AdapterCtx) -> bool {
    let Some(account) = login_account(ctx) else {
        return false;
    };
    let now = vigilrec_net::now_ms();
    let last = LAST_HEAL_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) >= HEAL_MIN_INTERVAL_MS
        && LAST_HEAL_MS
            .compare_exchange(
                last,
                now,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    {
        tracing::info!("soop 会话被服务端判失效（-6/515），作废会话并重登");
        sessions().invalidate(&account).await;
    }
    true
}

/// 取当前会话 Cookie：配置 `cookie` > 会话池（磁盘/内存） > 自动登录。
///
/// 会话池的持久化与单飞都在 [`vigilrec_net::TokenManager`] 里：重启后先读盘，
/// 不因为「刚启动还没人登录」让首轮成人房探测匿名落空。
async fn session_cookie(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    if !pc.cookie.trim().is_empty() {
        return Some(pc.cookie.clone());
    }
    let account = login_account(ctx)?;
    let refresh: vigilrec_net::RefreshFn = {
        let ctx = ctx.clone();
        let user = account.clone();
        let pass = pc.password.clone();
        std::sync::Arc::new(move || {
            let ctx = ctx.clone();
            let user = user.clone();
            let pass = pass.clone();
            Box::pin(async move {
                let cookie = login(&ctx, &user, &pass)
                    .await
                    .map_err(|e| vigilrec_net::TokenError::Refresh(e.to_string()))?;
                // 官方复检：偶发 `result:1` 却不给可用会话，这种不落盘。
                let st = login_state_with(&ctx, &cookie).await;
                if !st.is_login && !st.net_fail {
                    return Err(vigilrec_net::TokenError::Refresh(
                        "登录接口成功但复检 LOGIN_ID 为空".into(),
                    ));
                }
                tracing::info!(account = %user, "soop 自动登录成功，会话已落盘");
                Ok(vigilrec_net::TokenRecord::new(cookie, 0))
            })
        })
    };
    match sessions().get_or_refresh(&account, false, refresh).await {
        Ok(rec) => Some(rec.token),
        // 登录失败不阻断匿名取流，按未登录继续；留 warn 痕区分账号错与风控。
        Err(e) => {
            tracing::warn!(error = %e, "soop 自动登录失败，本轮按未登录继续");
            None
        }
    }
}

/// 会话池里**已有**的 Cookie（不触发登录、不等待）。
///
/// 只读当前会话：配置 `cookie` > 会话池 `peek`（磁盘/内存）。给「匿名也能用」
/// 的接口（分类/列表）用，避免一次慢登录阻塞读路径。
async fn session_peek(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    if !pc.cookie.trim().is_empty() {
        return Some(pc.cookie.clone());
    }
    let account = login_account(ctx)?;
    sessions().peek(&account).await.map(|r| r.token)
}

/// 带**登录态**的请求头（soop_headers 的会话版）。
///
/// `soop_headers` 只读配置 `cookie`（静态、同步、可安全用于已解析请求）；
/// 需要登录态的请求（aid/assign，19+/限区房）走这条：自动登录是异步的。
async fn soop_headers_authed(ctx: &AdapterCtx, referer: Option<String>) -> Vec<(String, String)> {
    let mut h = soop_headers(ctx, referer);
    h.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
    if let Some(cookie) = session_cookie(ctx).await {
        h.push(("cookie".into(), cookie));
    }
    h
}

/// 请求头基线（对齐 refs `baseHeaders` + 可选 Cookie）。
fn soop_headers(ctx: &AdapterCtx, referer: Option<String>) -> Vec<(String, String)> {
    let mut h = vec![
        ("user-agent".into(), WEB_UA.into()),
        ("origin".into(), ORIGIN.into()),
        (
            "referer".into(),
            referer.unwrap_or_else(|| format!("{ORIGIN}/")),
        ),
        ("accept".into(), "application/json, text/plain, */*".into()),
        // 语言头决定播放页 `szBroadTitleTranslate` 的语种（实测：ko-KR 下该字段
        // 回韩文原文、zh-CN 下回中文译文）。取流字段（nBroadNo/RESULT/AID/RMD）
        // 与语言无关，故统一要中文，房间标题才不会「候选中中文、列表里韩文」。
        ("accept-language".into(), "zh-CN,zh;q=0.9,en;q=0.8".into()),
    ];
    if let Some(cookie) = cookie(ctx) {
        h.push(("cookie".into(), cookie));
    }
    h
}

/// 房间 URL → `(频道, 路径场次号, 明确下播, 房密码)`。
///
/// 支持 `play.sooplive.com/<频道>`、`/<频道>/<场次号>`、下播重定向形态
/// `/<频道>/null` 与裸频道 ID；`?pwd=` 查询参数是密码房的房密码。
fn room_id(url: &str) -> Result<(String, String, bool, String), SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("soop 房间为空".into()));
    }
    let (head, query) = u.split_once('?').unwrap_or((u, ""));
    let head = head.trim_end_matches('/');
    if !head.contains('/') {
        // 裸频道 ID。
        return Ok((
            head.to_string(),
            String::new(),
            false,
            query
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "pwd")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default(),
        ));
    }
    let path = head
        .split_once("://")
        .map(|(_, r)| r)
        .and_then(|r| r.split_once('/'))
        .map(|(_, r)| r)
        .unwrap_or("");
    // 纯域名（无路径）解析不出频道。
    if path.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "无法解析 soop 频道: {url}"
        )));
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let channel = parts.first().copied().unwrap_or("").to_string();
    if channel.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "无法解析 soop 频道: {url}"
        )));
    }
    let second = parts.get(1).copied().unwrap_or("").to_ascii_lowercase();
    let explicit_offline = second == "null";
    let path_bno =
        if !explicit_offline && second.chars().all(|c| c.is_ascii_digit()) && !second.is_empty() {
            parts[1].to_string()
        } else {
            String::new()
        };
    let pwd = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "pwd")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    Ok((channel, path_bno, explicit_offline, pwd))
}

/// 页面 `window.nBroadNo` 三态：`(场次号, 是否读到)`。
///
/// 数字=在播；`null`=明确下播；字段缺失=未知（才允许回退路径场次号）。
fn parse_broad_no(body: &str) -> (String, bool) {
    const KEY: &str = "window.nBroadNo";
    let Some(i) = body.find(KEY) else {
        return (String::new(), false);
    };
    let rest = body[i + KEY.len()..].trim_start();
    let Some(rest) = rest.strip_prefix('=') else {
        return (String::new(), false);
    };
    let tok: String = rest
        .trim_start()
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != ';')
        .collect();
    if tok == "null" {
        return (String::new(), true);
    }
    if !tok.is_empty() && tok.chars().all(|c| c.is_ascii_digit()) {
        return (tok, true);
    }
    (String::new(), false)
}

/// 页面脚本里 `window.<name> = '...'`（或双引号）的字符串变量值。
fn parse_window_string(body: &str, name: &str) -> String {
    let key = format!("window.{name}");
    let Some(i) = body.find(&key) else {
        return String::new();
    };
    let rest = &body[i + key.len()..];
    let Some(rest) = rest.find('=').map(|eq| &rest[eq + 1..]) else {
        return String::new();
    };
    let rest = rest.trim_start();
    let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
        return String::new();
    };
    let bytes = rest.as_bytes();
    let mut end = 1;
    while end < bytes.len() {
        if bytes[end] == b'\\' {
            end += 2;
            continue;
        }
        if bytes[end] as char == quote {
            break;
        }
        end += 1;
    }
    if end >= bytes.len() {
        return String::new();
    }
    unescape_js(&rest[1..end])
}

/// 展开 JS 字符串转义（`\n` `\t` `\r` 与 `\"` `\'` `\\` `\/` 直取）。
fn unescape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 在播截图归一：`//liveimg...` 补 `https:`；下播占位图（blind_background）不用。
///
/// 链接末尾的 `?<随机数字>` 是上游每次探测都变的缓存破坏参数，同一张图会
/// 变成不同 URL：保留它会让房间封面每次探测都变，前端封面 key 变化后重挂载
/// 闪烁，还会打穿 `/api/cover` 的按 URL 缓存。统一去掉 query/fragment。
fn normalize_thumb(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains("blind_background") {
        return None;
    }
    let full = raw
        .strip_prefix("//")
        .map(|r| format!("https://{r}"))
        .unwrap_or_else(|| raw.to_string());
    let clean = full
        .split(['?', '#'])
        .next()
        .unwrap_or(full.as_str())
        .trim_end_matches('/');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

/// 页面口径合并：页面 `nBroadNo` 优先，缺失才回退路径场次号。
///
/// 数字=在播；`null`（页面或路径）=明确下播；两者都取不到=未知。
fn resolve_broad_no(
    path_bno: &str,
    page_bno: &str,
    page_found: bool,
    path_offline: bool,
) -> (String, bool, bool) {
    if page_found && !page_bno.is_empty() {
        return (page_bno.to_string(), true, false);
    }
    if page_found {
        return (String::new(), false, true);
    }
    if path_offline {
        return (String::new(), false, true);
    }
    if !path_bno.is_empty() {
        return (path_bno.to_string(), true, false);
    }
    (String::new(), false, false)
}

/// 调度接口的 `return_type` 与 `CHANNEL.CDN` 命名不一致（refs `mapCDNType`）。
fn map_cdn_type(cdn: &str) -> String {
    // 2026-12-20 实测修正：`gcp_cdn` 本身可用，返回 CloudFront 全球节点
    // （`live-global-cdn-v02.sooplive.com`，`via: *.cloudfront.net`），官方 APK
    // 播放用的就是这一支（模拟器媒体连接落在 18.65.14.x:80，同 /24）。
    // 早前「gcp_cdn 回 Not Found」是把 `gcp_cdn_pc_web` 的 404 外推了。
    // 实测同一房间：gcp 单分片 41 Mbps / 清单 344ms，gs 31 Mbps / 554ms，
    // 故 gcp 原样使用；只有 `gs_cdn` 才补 `_pc_web` 后缀。
    if cdn.contains("gcp_cdn") {
        "gcp_cdn".into()
    } else if cdn.contains("gs_cdn") {
        "gs_cdn_pc_web".into()
    } else if cdn.contains("lg_cdn") {
        "lg_cdn_pc_web".into()
    } else {
        cdn.to_string()
    }
}

/// 调度接口的 broad_key（refs `buildBroadKey`）。
fn build_broad_key(bno: &str, quality: &str) -> String {
    format!("{bno}-common-{quality}-hls")
}

/// `VIEWPRESET` 就绪：过滤无名/auto 档并按高度降序（接口给的是低→高）。
fn sort_presets(presets: Vec<Preset>) -> Vec<Preset> {
    let mut v: Vec<Preset> = presets
        .into_iter()
        .filter(|p| !p.name.is_empty() && !p.name.eq_ignore_ascii_case("auto"))
        .collect();
    v.sort_by(|a, b| b.height.cmp(&a.height).then(b.bps.cmp(&a.bps)));
    v
}

/// 档位选择：`0`=最高档；非 0 取最接近该短边高度的档（同距离取更高）。
fn select_preset(presets: &[Preset], preferred: u32) -> Option<&Preset> {
    let first = presets.first()?;
    if preferred == 0 {
        return Some(first);
    }
    presets
        .iter()
        .min_by_key(|p| (p.height.abs_diff(preferred), std::cmp::Reverse(p.height)))
}

/// `CHANNEL.RESULT` → 语义态（OK 由调用方单独走成功路径）。
fn status_for_result(result: i64, need_pwd: bool) -> LiveStatus {
    match result {
        RESULT_LOGIN => LiveStatus::AuthRequired,
        RESULT_EMPTY => LiveStatus::Offline,
        RESULT_BLOCK => LiveStatus::Restricted,
        _ if need_pwd => LiveStatus::Private,
        _ => LiveStatus::Unknown,
    }
}

/// `type=live` 响应的 `CHANNEL` 提取。
fn parse_channel(
    j: &serde_json::Value,
) -> (
    i64,
    String,
    String,
    String,
    String,
    String,
    bool,
    Vec<Preset>,
) {
    let c = j.get("CHANNEL");
    let str = |k: &str| -> String {
        c.and_then(|c| c.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let result = c
        .and_then(|c| c.get("RESULT"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let presets = c
        .and_then(|c| c.get("VIEWPRESET"))
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|p| Preset {
                    label: p
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name: p
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    height: p
                        .get("label_resolution")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                    bps: p.get("bps").and_then(|v| v.as_u64()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    let need_pwd = str("BPWD").eq_ignore_ascii_case("Y");
    (
        result,
        str("BNO"),
        str("BJNICK"),
        str("TITLE"),
        str("RMD"),
        str("CDN"),
        need_pwd,
        presets,
    )
}

/// `player_live_api.php` 的公共表单前缀（对齐 refs `fetchChannelInfo`/`fetchAid`）。
fn api_form<'a>(
    channel: &'a str,
    bno: &'a str,
    pwd: &'a str,
    kind: &'a str,
    quality: &'a str,
) -> Vec<(&'static str, &'a str)> {
    let mut form = vec![
        ("from_api", "0"),
        ("mode", "landing"),
        ("player_type", "html5"),
        ("stream_type", "common"),
        ("type", kind),
        ("bid", channel),
        ("bno", bno),
        ("pwd", pwd),
    ];
    if kind == "aid" {
        form.push(("quality", quality));
    }
    form
}

async fn post_api(
    ctx: &AdapterCtx,
    form: &[(&'static str, &str)],
) -> Result<vigilrec_net::HttpResponse, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = soop_headers_authed(ctx, None).await;
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = vigilrec_net::form_encode(form);
    Ok(http.post(CHANNEL_API, &headers, body).await?)
}

/// 调度取 `view_url`（refs `fetchViewURL`：RMD 去尾斜杠拼接，不是绝对路径 base）。
/// 回退档：首选 `return_type` 调度失败（非 2xx / 无 `view_url`）时再试这一档。
///
/// 对齐官方 APK：它播放用的是 `gcp_cdn`（CloudFront 全球节点，实测单连接
/// 10 Mbps 稳定）；`gs_cdn_pc_web`（韩国 gs 源站）留作回退，避免上游调度
/// 某支线临时 404 时整场取流失败。
const FALLBACK_RETURN_TYPE: &str = "gs_cdn_pc_web";

async fn fetch_view_url(
    ctx: &AdapterCtx,
    rmd: &str,
    cdn: &str,
    bno: &str,
    quality: &str,
) -> Result<String, SourceError> {
    let primary = map_cdn_type(cdn);
    let mut chains = vec![primary.as_str()];
    if primary != FALLBACK_RETURN_TYPE {
        chains.push(FALLBACK_RETURN_TYPE);
    }
    let mut last: Option<SourceError> = None;
    for return_type in chains {
        match fetch_view_url_once(ctx, rmd, return_type, bno, quality).await {
            Ok(v) => return Ok(v),
            Err(e @ SourceError::RateLimited { .. }) => return Err(e),
            Err(e) => {
                tracing::debug!(
                    return_type,
                    error = %e,
                    "soop assign 失败，尝试下一支线"
                );
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| SourceError::Upstream("soop assign 无可用支线".into())))
}

async fn fetch_view_url_once(
    ctx: &AdapterCtx,
    rmd: &str,
    return_type: &str,
    bno: &str,
    quality: &str,
) -> Result<String, SourceError> {
    let url = format!(
        "{}/broad_stream_assign.html?return_type={}&broad_key={}",
        rmd.trim_end_matches('/'),
        return_type,
        build_broad_key(bno, quality),
    );
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = http
        .get(&url, &soop_headers_authed(ctx, None).await)
        .await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "soop assign 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "soop assign HTTP {}",
            resp.status
        )));
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("soop assign 解析失败: {e}")))?;
    let view_url = j
        .get("view_url")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if view_url.is_empty() {
        return Err(SourceError::Upstream(format!(
            "soop assign 无 view_url（return_type={return_type} quality={quality}）"
        )));
    }
    Ok(view_url)
}

/// `view_url` 追加 aid（`?`/`&` 自适应，等价 refs 的 `searchParams.set`）。
fn with_aid(view_url: &str, aid: &str) -> String {
    let sep = if view_url.contains('?') { '&' } else { '?' };
    format!("{view_url}{sep}aid={aid}")
}

/// 最终清单的请求头（refs 代理对清单/分片带 baseHeaders + Cookie；
/// 公开房实测免头也 200，带头是保守口径）。
/// HLS 拉流头。`cookie` 由调用方在异步上下文里先用 [`session_cookie`]
/// 解析好再传入（19+/限区房没有会话 Cookie 会被网关 403）。
fn plan_headers(cookie: Option<String>) -> Vec<(String, String)> {
    let mut h = vec![
        ("user-agent".into(), WEB_UA.into()),
        ("referer".into(), format!("{ORIGIN}/")),
        ("origin".into(), ORIGIN.into()),
    ];
    if let Some(cookie) = cookie {
        h.push(("cookie".into(), cookie));
    }
    h
}

/// 组装 HLS 计划：清单地址先尝试明文 HTTP，并声明「单连接顺序拉片」。
async fn hls_plan(ctx: &AdapterCtx, cookie: Option<String>, url: String) -> StreamPlan {
    let headers = plan_headers(cookie);
    let url = media_plain_http(ctx, &url, &headers).await;
    StreamPlan::Hls(HlsPlan {
        single_connection: true,
        url,
        alternates: Vec::new(),
        headers,
        proxy: ProxyLeg::Cdn,
        keys: HlsKeys::PLAIN,
        // 单清晰度清单（无 master），下游不再选档。
        variant: VariantPolicy::HighestBitrate,
    })
}

/// 明文 HTTP 可用性缓存（`host -> (是否可用, 探测时间)`）。
///
/// 探测是每次取流多发的一个清单请求，同一个边缘没必要反复探；按 host 缓存
/// 10 分钟，过期后重新探测，避免一次网络抖动把该 host 永久钉在 https。
static PLAIN_HTTP_OK: OnceLock<std::sync::Mutex<HashMap<String, (bool, std::time::Instant)>>> =
    OnceLock::new();
const PLAIN_HTTP_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// 把清单地址换成明文 HTTP（对齐官方 APK 的媒体面）。
///
/// APK 的分片全部走 `http://…:80`，同一边缘实测比 TLS 快一倍（0.65 s vs
/// 1.25 s），且省掉握手失败这一整类抖动。风险是少数网络对明文有劫持/阻断，
/// 所以先用带 `?aid=` 的真实清单地址探一次（4 s 超时）：状态 200 且首行
/// `#EXTM3U` 才换，否则原样保留 https。分片是相对路径，会跟随清单的 scheme，
/// 不需要逐片改写。
async fn media_plain_http(ctx: &AdapterCtx, url: &str, headers: &Headers) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_string();
    };
    let host = rest.split('/').next().unwrap_or_default().to_string();
    let cache = PLAIN_HTTP_OK.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Some((ok, at)) = cache.lock().ok().and_then(|m| m.get(&host).copied()) {
        if at.elapsed() < PLAIN_HTTP_TTL {
            return if ok {
                format!("http://{rest}")
            } else {
                url.to_string()
            };
        }
    }
    let plain = format!("http://{rest}");
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Cdn);
    let ok = match http.get(&plain, headers).await {
        Ok(resp) => {
            resp.status == 200
                && String::from_utf8_lossy(&resp.body)
                    .trim_start()
                    .starts_with("#EXTM3U")
        }
        Err(e) => {
            tracing::debug!(error = %e, host = %host, "soop 明文清单探测失败，保留 https");
            false
        }
    };
    if let Ok(mut m) = cache.lock() {
        m.insert(host.clone(), (ok, vigilrec_config::clock::mono()));
    }
    if ok {
        tracing::debug!(host = %host, "soop 媒体面切明文 HTTP（对齐 APK）");
        plain
    } else {
        url.to_string()
    }
}

/// 已选档位缓存：断流轻量刷新只重打 aid + assign 两发（aid 同场长效，refs
/// 实测 110 分钟），场次号变了就走完整 probe。
#[derive(Clone)]
struct AidSession {
    bno: String,
    quality: String,
    rmd: String,
    cdn: String,
    at: Instant,
}

type AidCache = tokio::sync::Mutex<HashMap<String, AidSession>>;
static AID_CACHE: OnceLock<AidCache> = OnceLock::new();
const AID_TTL: Duration = Duration::from_secs(600);

fn aid_cache() -> &'static AidCache {
    AID_CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

/// 档位策略来源：`extra.quality`（`0`/缺省 = 最高档）。
fn preferred_resolution(ctx: &AdapterCtx) -> u32 {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("quality"))
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// 一次取流的入参（`fetch_stream_for` 的上下文打包，避免超长参数表）。
struct StreamTarget<'a> {
    channel: &'a str,
    bno: &'a str,
    pwd: &'a str,
    rmd: &'a str,
    cdn: &'a str,
    presets: &'a [Preset],
    preferred: u32,
}

/// 单房间一次取流：type=aid → assign → `view_url?aid=`。
///
/// 每个清晰度一发 aid + 一发 assign；选中的档位失败时依次降档重试
/// （refs 对整档位表逐档尝试，单档失败只是 continue）。
async fn fetch_stream_for(
    ctx: &AdapterCtx,
    t: &StreamTarget<'_>,
) -> Result<(String, String), SourceError> {
    let channel = t.channel;
    let bno = t.bno;
    let pwd = t.pwd;
    let rmd = t.rmd;
    let cdn = t.cdn;
    let presets = t.presets;
    let preferred = t.preferred;
    // 就近选档失败后从次高往下兜底。
    let mut order: Vec<&Preset> = presets.iter().collect();
    if let Some(pos) = order
        .iter()
        .position(|p| select_preset(presets, preferred).is_some_and(|s| std::ptr::eq(*p, s)))
    {
        let selected = order.remove(pos);
        order.insert(0, selected);
    }
    let mut last: Option<SourceError> = None;
    for p in &order {
        let form = api_form(channel, bno, pwd, "aid", &p.name);
        let resp = post_api(ctx, &form).await?;
        if !(200..300).contains(&resp.status) {
            last = Some(SourceError::Upstream(format!(
                "soop aid HTTP {}",
                resp.status
            )));
            continue;
        }
        let j: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("soop aid 解析失败: {e}")))?;
        let (result, _, _, _, _, _, _, _) = parse_channel(&j);
        let aid = j
            .pointer("/CHANNEL/AID")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if result != RESULT_OK || aid.is_empty() {
            tracing::warn!(channel = %channel, quality = %p.name, result, "soop aid 申请失败");
            last = Some(SourceError::Upstream(format!("soop aid RESULT={result}")));
            continue;
        }
        let view_url = match fetch_view_url(ctx, rmd, cdn, bno, &p.name).await {
            Ok(u) => u,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        return Ok((with_aid(&view_url, &aid), p.name.clone()));
    }
    Err(last.unwrap_or_else(|| SourceError::Upstream("soop 无可用档位".into())))
}

#[async_trait]
impl SourceAdapter for Soop {
    fn name(&self) -> &'static str {
        "soop"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("sooplive.com")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let (channel, path_bno, path_offline, pwd) = room_id(room.url)?;
        let page_url = format!("{}/{}", host(ctx), channel);
        // 第 1 步：播放页取场次号（HTML 页走 browse 腿）。
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
        // 页面按登录态取：19+/限区房在匿名口径下可能被换成确认页（实测公开与
        // 成人房匿名也给 `nBroadNo`，带会话只是保守口径）；登录失败自动回落匿名。
        let page_headers = soop_headers_authed(ctx, Some(page_url.clone())).await;
        let page = http.get(&page_url, &page_headers).await?;
        if page.status == 429 {
            return Ok(Probe::offline(channel, LiveStatus::RateLimited));
        }
        let page_body = if (200..300).contains(&page.status) {
            // 重定向后的最终地址可能带路径场次号（官方下播时重定向成 /<频道>/null）。
            String::from_utf8_lossy(&page.body).into_owned()
        } else {
            String::new()
        };
        let (page_bno, page_found) = if page_body.is_empty() {
            (String::new(), false)
        } else {
            parse_broad_no(&page_body)
        };
        let (bno, living, explicit_offline) =
            resolve_broad_no(&path_bno, &page_bno, page_found, path_offline);
        // 页面元信息兜底（接口失败/缺字段时还有页面那句话）。
        let page_nick = parse_window_string(&page_body, "szBjNick");
        // 标题：页面同时给原文 `szBroadTitle` 与译文 `szBroadTitleTranslate`
        // （语种随 `Accept-Language`，我们统一要中文），缺译文才回退原文。
        let page_title_zh = parse_window_string(&page_body, "szBroadTitleTranslate");
        let page_title = parse_window_string(&page_body, "szBroadTitle");
        let cover = normalize_thumb(&parse_window_string(&page_body, "szBroadThumPath"));
        if !living {
            // 明确下播 vs 取不到场次号：后者不是「没开播」，不判 Offline。
            let status = if explicit_offline {
                LiveStatus::Offline
            } else {
                LiveStatus::Unknown
            };
            return Ok(Probe::offline(channel, status));
        }

        // 第 2 步：房间主信息（登录失效时自愈重登后重发一次）。
        let form = api_form(&channel, &bno, &pwd, "live", "");
        let mut resp = post_api(ctx, &form).await?;
        if resp.status == 515 && relogin_heal(ctx).await {
            // SOOP 网关的「没登录」回执（refs noteRisk 明确不算风控）。
            resp = post_api(ctx, &form).await?;
        }
        if resp.status == 515 {
            return Ok(Probe::offline(channel, LiveStatus::AuthRequired));
        }
        if resp.status == 429 {
            return Ok(Probe::offline(channel, LiveStatus::RateLimited));
        }
        if !(200..300).contains(&resp.status) {
            return Ok(Probe::offline(channel, LiveStatus::Unknown));
        }
        let j: serde_json::Value = match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "soop player_live_api 解析失败，落 unknown");
                return Ok(Probe::offline(channel, LiveStatus::Unknown));
            }
        };
        let (
            mut result,
            mut api_bno,
            mut nick,
            mut title,
            mut rmd,
            mut cdn,
            mut need_pwd,
            mut presets,
        ) = parse_channel(&j);
        if result == RESULT_LOGIN && relogin_heal(ctx).await {
            // -6 = 登录失效：清缓存重登后重发一次。
            resp = post_api(ctx, &form).await?;
            if resp.status != 515 && (200..300).contains(&resp.status) {
                match serde_json::from_slice(&resp.body) {
                    Ok(j2) => {
                        let (r2, b2, n2, t2, rm2, cd2, np2, pr2): (
                            i64,
                            String,
                            String,
                            String,
                            String,
                            String,
                            bool,
                            Vec<Preset>,
                        ) = parse_channel(&j2);
                        result = r2;
                        api_bno = b2;
                        nick = n2;
                        title = t2;
                        rmd = rm2;
                        cdn = cd2;
                        need_pwd = np2;
                        presets = pr2;
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "soop 重登后player_live_api 解析失败，落 unknown");
                        return Ok(Probe::offline(channel, LiveStatus::Unknown));
                    }
                }
            }
        }
        if result == RESULT_LOGIN {
            return Ok(Probe {
                status: LiveStatus::AuthRequired,
                raw_status: Some("-6".into()),
                flags: ProbeFlags::NONE,
                title: String::new(),
                streamer: if nick.is_empty() {
                    channel.clone()
                } else {
                    nick
                },
                cover: None,
                opaque: None,
            });
        }
        if need_pwd && pwd.is_empty() {
            return Ok(Probe::offline(channel, LiveStatus::Private));
        }
        if result != RESULT_OK {
            // 0 = 空（下播竞态，判离线）；-2 = block；其余未知。
            let status = status_for_result(result, need_pwd);
            return Ok(Probe {
                status,
                raw_status: Some(result.to_string()),
                flags: ProbeFlags::NONE,
                title: String::new(),
                streamer: if nick.is_empty() {
                    channel.clone()
                } else {
                    nick
                },
                cover: None,
                opaque: None,
            });
        }
        let bno = if api_bno.is_empty() { bno } else { api_bno };
        // 没有档位就没有可下发的播放地址：resolve 也要求 presets 非空（否则报
        // opaque 不完整）。这里先判掉，避免「probe 说在线、resolve 必失败」。
        if bno.is_empty() || rmd.is_empty() || presets.is_empty() {
            return Ok(Probe::offline(channel, LiveStatus::Unknown));
        }
        let streamer = [nick, page_nick, channel.clone()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| channel.clone());
        // 标题优先级：页面中文译文 > 接口 TITLE（原文） > 页面原文。
        let title = [page_title_zh, title, page_title]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let presets_json: Vec<serde_json::Value> = sort_presets(presets)
            .into_iter()
            .map(|p| {
                serde_json::json!({
                    "label": p.label,
                    "name": p.name,
                    "height": p.height,
                    "bps": p.bps,
                })
            })
            .collect();
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some("live".into()),
            flags: ProbeFlags::NONE,
            title,
            streamer,
            cover,
            opaque: Some(ProbeData(serde_json::json!({
                "channel": channel,
                "bno": bno,
                "rmd": rmd,
                "cdn": cdn,
                "pwd": pwd,
                "presets": presets_json,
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
            .ok_or_else(|| SourceError::Upstream("soop probe 缺少 opaque".into()))?;
        let channel = data
            .0
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let bno = data
            .0
            .get("bno")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let rmd = data
            .0
            .get("rmd")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let cdn = data
            .0
            .get("cdn")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let pwd = data
            .0
            .get("pwd")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let presets: Vec<Preset> = data
            .0
            .get("presets")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .map(|p| Preset {
                        label: p
                            .get("label")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        name: p
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        height: p.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                        bps: p.get("bps").and_then(|v| v.as_u64()).unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        if channel.is_empty() || bno.is_empty() || rmd.is_empty() || presets.is_empty() {
            return Err(SourceError::Upstream("soop opaque 不完整".into()));
        }
        let preferred = preferred_resolution(ctx);
        let (url, quality) = fetch_stream_for(
            ctx,
            &StreamTarget {
                channel: &channel,
                bno: &bno,
                pwd: &pwd,
                rmd: &rmd,
                cdn: &cdn,
                presets: &presets,
                preferred,
            },
        )
        .await?;
        // 记录轻量刷新凭据（场次号 + 档位 + 调度参数）。
        {
            let mut map = aid_cache().lock().await;
            map.retain(|_, s| s.at.elapsed() <= AID_TTL);
            map.insert(
                channel.clone(),
                AidSession {
                    bno: bno.clone(),
                    quality,
                    rmd: rmd.clone(),
                    cdn: cdn.clone(),
                    at: vigilrec_config::clock::mono(),
                },
            );
        }
        Ok(hls_plan(ctx, session_cookie(ctx).await, url).await)
    }

    /// 断流轻量刷新：缓存未过期时只重打 `type=aid` + `assign` 两发换新 aid
    /// （aid 同场长效但会轮换，refs 靠留存重签同思路）。无缓存/过期/失败一律
    /// 返回 `None`，调用方回退完整 probe。
    async fn refresh_stream(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Option<StreamPlan> {
        let (channel, _bno, _offline, pwd) = room_id(room.url).ok()?;
        let sess = {
            let map = aid_cache().lock().await;
            let s = map.get(&channel)?;
            if s.at.elapsed() > AID_TTL {
                return None;
            }
            s.clone()
        };
        let form = api_form(&channel, &sess.bno, &pwd, "aid", &sess.quality);
        let resp = post_api(ctx, &form).await.ok()?;
        if !(200..300).contains(&resp.status) {
            tracing::debug!(status = resp.status, "soop 轻量刷新 aid 非 2xx，回退慢路径");
            return None;
        }
        let j: serde_json::Value = serde_json::from_slice(&resp.body).ok()?;
        let result = j
            .pointer("/CHANNEL/RESULT")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let aid = j
            .pointer("/CHANNEL/AID")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if result != RESULT_OK || aid.is_empty() {
            tracing::debug!(result, "soop 轻量刷新 aid 被拒，回退慢路径");
            return None;
        }
        let view_url = fetch_view_url(ctx, &sess.rmd, &sess.cdn, &sess.bno, &sess.quality)
            .await
            .ok()?;
        {
            let mut map = aid_cache().lock().await;
            if let Some(s) = map.get_mut(&channel) {
                s.at = vigilrec_config::clock::mono();
            }
        }
        tracing::debug!(room = %channel, "soop 轻量刷新清单地址成功");
        Some(hls_plan(ctx, session_cookie(ctx).await, with_aid(&view_url, &aid)).await)
    }
}

/// SOOP 分类大类（App 首页「全部 / 游戏 / IRL / 体育」），由接口动态下发。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SoopCategoryTheme {
    /// 大类号（`sub_theme_id`：game/bora/sports）。
    pub id: String,
    /// 大类名（接口原值：Games/IRL/Sports）。
    pub name: String,
    /// 大类在线观众数（各叶子之和，对应 App 的「所有游戏/观看全部」卡片）。
    pub view_cnt: u64,
    /// 大类下的小类分组；无分组（如 `all` 推荐流）时为空数组。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<SoopCategorySection>,
}

/// 大类下的小类分组（App 分类页的卡片组，如 IRL 的 Talk/Cam、Music）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SoopCategorySection {
    /// 分组 id（`group_id`）。
    pub id: String,
    pub name: String,
    /// 分组在线观众数（组内叶子之和）。
    pub view_cnt: u64,
    /// 分组内的叶子分类（`category_no` 用于拉房间列表）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<SoopCategoryNode>,
}

/// 叶子分类。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SoopCategoryNode {
    pub id: String,
    pub name: String,
    /// 在线观众数（`categoryList` 的 `view_cnt`；成人分类不在列表内，取 0）。
    pub view_cnt: u64,
}

/// 拉全部分类的在线观众数（`m=categoryList`，按 `view_cnt` 降序）。
///
/// App 分类卡片上的数字就来自这里。实测 `nListCnt=600` **一次拿全 560 条**
/// （`has_more_list=false`），不用再翻 6 页；只有接口改限才会继续翻页。
/// 覆盖三棵大类树的全部非成人叶子（成人 `00300000` 不在列表内）。
async fn fetch_category_view_counts(ctx: &AdapterCtx) -> Result<HashMap<String, u64>, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
    let mut out = HashMap::new();
    let mut page = 1u32;
    loop {
        let url = format!(
            "{SCH_CATEGORY_API}?m=categoryList&szPlatform=mobile&nPageNo={page}&nListCnt=600"
        );
        let headers = soop_apk_headers(ctx, "https://sch.sooplive.com/").await;
        let resp = http.get(&url, &headers).await?;
        if !(200..300).contains(&resp.status) {
            return Err(SourceError::Upstream(format!(
                "soop 分类计数 HTTP {}",
                resp.status
            )));
        }
        let j: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| SourceError::Upstream(format!("soop 分类计数解析失败: {e}")))?;
        let group = j
            .get("data")
            .and_then(|d| d.get("groups"))
            .and_then(|v| v.as_array())
            .and_then(|gs| gs.first());
        let contents = group
            .and_then(|g| g.get("contents"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for c in &contents {
            let id = str_of(c, "category_no");
            if id.is_empty() {
                continue;
            }
            out.insert(id, c.get("view_cnt").and_then(json_u64).unwrap_or(0));
        }
        let more = group
            .and_then(|g| g.get("has_more_list"))
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        // 防呆上限：接口异常时不无限翻页。
        if !more || contents.is_empty() || page >= 20 {
            break;
        }
        page += 1;
    }
    Ok(out)
}

/// 拉大类列表（`broad/category/a/all`），按 `sub_theme_order` 排序。
async fn fetch_category_themes(ctx: &AdapterCtx) -> Result<Vec<(String, String)>, SourceError> {
    let j = soop_category_get(ctx, CATEGORY_THEME_API, "soop 大类列表").await?;
    let mut themes = Vec::new();
    let groups = j
        .get("data")
        .and_then(|d| d.get("groups"))
        .and_then(|v| v.as_array());
    for g in groups.into_iter().flatten() {
        if g.get("content_type").and_then(|v| v.as_str()) != Some("subTheme") {
            continue;
        }
        for c in g
            .get("contents")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let id = str_of(c, "sub_theme_id");
            if id.is_empty() {
                continue;
            }
            let order = c
                .get("sub_theme_order")
                .and_then(|v| v.as_i64())
                .unwrap_or(i64::MAX);
            themes.push((order, id, str_of(c, "name")));
        }
    }
    themes.sort_by_key(|t| t.0);
    Ok(themes.into_iter().map(|(_, id, name)| (id, name)).collect())
}

/// 拉某大类下的小类分组（`broad/category/a/{sub_theme_id}`），跳过没有叶子的分组。
async fn fetch_category_sections(
    ctx: &AdapterCtx,
    theme: &str,
) -> Result<Vec<SoopCategorySection>, SourceError> {
    let url = format!(
        "{CATEGORY_SECTION_API}/{}",
        vigilrec_net::percent_encode(theme)
    );
    let j = soop_category_get(ctx, &url, "soop 小类分组").await?;
    let mut out = Vec::new();
    for g in j
        .get("data")
        .and_then(|d| d.get("group"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let categories: Vec<SoopCategoryNode> = g
            .get("category")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let id = str_of(c, "category_no");
                if id.is_empty() {
                    None
                } else {
                    Some(SoopCategoryNode {
                        id,
                        name: str_of(c, "name"),
                        view_cnt: 0,
                    })
                }
            })
            .collect();
        if categories.is_empty() {
            continue;
        }
        out.push(SoopCategorySection {
            id: str_of(g, "group_id"),
            name: str_of(g, "name"),
            view_cnt: 0,
            categories,
        });
    }
    Ok(out)
}

/// 分类/列表请求头：**只复用已有会话**（`peek`，不触发登录）+ APK UA + 中文语言头。
///
/// 这两类接口实测匿名可用（会话只影响少量 19+ 内容），而登录在单飞锁里可能
/// 等十几秒（传输抖动 + 退避重试）——不能让一次慢登录把下拉/列表堵住。
/// 语言头决定分类名与标题语种（`zh-CN` 返回中文）。
async fn soop_apk_headers(ctx: &AdapterCtx, referer: &str) -> Vec<(String, String)> {
    let mut headers = soop_headers(ctx, Some(referer.to_string()));
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
    if let Some(cookie) = session_peek(ctx).await {
        headers.push(("cookie".into(), cookie));
    }
    for h in headers.iter_mut() {
        if h.0.eq_ignore_ascii_case("user-agent") {
            h.1 = APK_UA.into();
        } else if h.0.eq_ignore_ascii_case("accept-language") {
            h.1 = "zh-CN,zh;q=0.9".into();
        }
    }
    headers
}

/// 分类接口公共 GET（APK UA + 登录会话 + 中文语言头）；非 2xx 视为上游错误。
async fn soop_category_get(
    ctx: &AdapterCtx,
    url: &str,
    what: &str,
) -> Result<serde_json::Value, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
    let headers = soop_apk_headers(ctx, "https://m.sooplive.com/").await;
    let resp = http.get(url, &headers).await?;
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "{what} HTTP {}",
            resp.status
        )));
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("{what}解析失败: {e}")))
}

/// 分类树进程内缓存（写入时刻 + 大类树，树里 `view_cnt` 恒为 0）。
///
/// 分类树结构变化极慢（天级），前端每次切平台都会请求一次，5 个上游请求
/// 串行 ≈7s 不可接受；TTL 内直接复用上次结果。观众数与树分开缓存（见下），
/// 读取时合并，这样慢的 `categoryList` 不会拖慢任何一个读请求。
/// 分类树缓存内容：写入时刻 + 三大类树 + `category_no → (sub_theme_id, group_id)` 索引。
struct CategoriesEntry {
    at: Instant,
    themes: Vec<SoopCategoryTheme>,
    /// 叶子分类 → 所属（大类, 分组）。列表请求必须带这两个参数，见
    /// [`Soop::list_rooms`] 的注释。
    group_of: HashMap<String, (String, String)>,
}

type CategoriesCache = Option<CategoriesEntry>;

/// 分类在线观众数缓存内容：写入时刻 + `category_no → view_cnt`。
type CategoryCountsCache = Option<(Instant, HashMap<String, u64>)>;

static CATEGORIES_CACHE: OnceLock<tokio::sync::Mutex<CategoriesCache>> = OnceLock::new();
/// 分类在线观众数缓存（`category_no → view_cnt`）。
static CATEGORY_COUNTS_CACHE: OnceLock<tokio::sync::Mutex<CategoryCountsCache>> = OnceLock::new();
/// 观众数后台拉取是否在飞（防并发重复拉）。
static CATEGORY_COUNTS_INFLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn categories_cache() -> &'static tokio::sync::Mutex<CategoriesCache> {
    CATEGORIES_CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn category_counts_cache() -> &'static tokio::sync::Mutex<CategoryCountsCache> {
    CATEGORY_COUNTS_CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// 分类树缓存有效期。
const CATEGORIES_TTL: Duration = Duration::from_secs(300);
/// 观众数缓存有效期（数字变化慢，长一点无妨）。
const CATEGORY_COUNTS_TTL: Duration = Duration::from_secs(600);

/// 取分类在线观众数：只返回缓存里已有的，慢的补拉丢给后台任务。
///
/// `sch.sooplive.com` 的 `categoryList` 实测 2.3–6s（一次 560 条），绝不能
/// 让下拉等它；数字是卡片装饰，晚到几秒完全可接受。
async fn category_counts(ctx: &AdapterCtx) -> HashMap<String, u64> {
    let guard = category_counts_cache().lock().await;
    let fresh = matches!(guard.as_ref(), Some((at, _)) if at.elapsed() <= CATEGORY_COUNTS_TTL);
    let cached = guard.as_ref().map(|(_, m)| m.clone()).unwrap_or_default();
    drop(guard);
    if !fresh && !CATEGORY_COUNTS_INFLIGHT.swap(true, std::sync::atomic::Ordering::AcqRel) {
        let ctx = ctx.clone();
        vigilrec_task::TaskSet::process_global().spawn("soop-category-counts", async move {
            match fetch_category_view_counts(&ctx).await {
                Ok(map) if !map.is_empty() => {
                    let mut g = category_counts_cache().lock().await;
                    *g = Some((vigilrec_config::clock::mono(), map));
                }
                Ok(_) => tracing::warn!("soop 分类观众数为空"),
                Err(e) => tracing::warn!(error = %e, "soop 分类观众数获取失败"),
            }
            CATEGORY_COUNTS_INFLIGHT.store(false, std::sync::atomic::Ordering::Release);
        });
    }
    cached
}

/// 把 `category_no → view_cnt` 合并进分类树，并按观众数降序（对齐 App 卡片顺序）。
fn apply_counts(list: &mut [SoopCategoryTheme], counts: &HashMap<String, u64>) {
    for t in list.iter_mut() {
        let mut total = 0u64;
        for g in t.groups.iter_mut() {
            let mut sum = 0u64;
            for c in g.categories.iter_mut() {
                c.view_cnt = counts.get(&c.id).copied().unwrap_or(0);
                sum += c.view_cnt;
            }
            g.view_cnt = sum;
            total += sum;
            g.categories.sort_by_key(|c| std::cmp::Reverse(c.view_cnt));
        }
        t.groups.sort_by_key(|g| std::cmp::Reverse(g.view_cnt));
        t.view_cnt = total;
    }
}

/// 列表页缓存（统一 [`crate::adapters::list_cache::ListCache`]）：按
/// `cate:order:page` 分键，60s 内直读；过期必回源；失败才退旧快照。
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

/// 拉一页 `/broad/a/` 列表（带统一缓存）。
async fn fetch_list_page(
    ctx: &AdapterCtx,
    cate: &str,
    order: &str,
    theme_id: &str,
    group_id: &str,
    page: u32,
) -> Result<Vec<RoomSummary>, SourceError> {
    let key = format!("{cate}:{order}:{page}");
    list_cache()
        .get_or_load(&key, || {
            fetch_list_page_uncached(ctx, cate, order, theme_id, group_id, page)
        })
        .await
}

/// 不带缓存的回源实现。
async fn fetch_list_page_uncached(
    ctx: &AdapterCtx,
    cate: &str,
    order: &str,
    theme_id: &str,
    group_id: &str,
    page: u32,
) -> Result<Vec<RoomSummary>, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
    let mut headers = soop_apk_headers(ctx, "https://m.sooplive.com/").await;
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = vigilrec_net::form_encode(&[
        ("platform", ""),
        ("sub_theme_id", theme_id),
        ("group_id", group_id),
        ("category_no", cate),
        ("strm_lang_type", "all"),
        ("current_page", &page.to_string()),
        ("order_by_column", order),
    ]);
    let resp = http.post(BROAD_A_API, &headers, body).await?;
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "soop 房间列表 HTTP {}",
            resp.status
        )));
    }
    let j: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("soop 房间列表解析失败: {e}")))?;
    Ok(live_contents(&j).iter().filter_map(to_room).collect())
}

impl Soop {
    /// 拉取分类树（大类 → 分组 → 叶子分类 + 在线观众数），对齐 App 首页三层结构。
    ///
    /// 不硬编码任何平台分类：大类 / 分组 / 叶子全部来自接口，含 19+
    /// （三棵树末组 `group_id="adult"` → `00300000`）。`all` 大类是 App 的
    /// 推荐流、没有二级树，不下发分类选项。观众数来自 `categoryList`，
    /// 叶子/分组/大类按观众数降序（对齐 App 卡片顺序）。
    ///
    /// 性能：树 `CATEGORIES_TTL` 内命中缓存（≈0ms），未命中时大类 + 三棵小类树
    /// 并行（≈1s）；观众数只从缓存合并，缺失时后台补拉，不参与等待。
    pub async fn categories(ctx: &AdapterCtx) -> Result<Vec<SoopCategoryTheme>, SourceError> {
        let cached = {
            let guard = categories_cache().lock().await;
            match guard.as_ref() {
                Some(e) if e.at.elapsed() <= CATEGORIES_TTL => Some(e.themes.clone()),
                _ => None,
            }
        };
        let mut out = match cached {
            Some(list) => list,
            None => {
                let themes = fetch_category_themes(ctx).await?;
                // `all` 是 App 推荐流，没有二级树，不下发。
                let wanted: Vec<(String, String)> =
                    themes.into_iter().filter(|(id, _)| id != "all").collect();
                let fetched = futures::future::join_all(
                    wanted
                        .iter()
                        .map(|(id, _)| fetch_category_sections(ctx, id)),
                )
                .await;
                let mut built = Vec::with_capacity(wanted.len());
                for ((id, name), sections) in wanted.into_iter().zip(fetched) {
                    let groups = sections?;
                    if groups.is_empty() {
                        continue;
                    }
                    built.push(SoopCategoryTheme {
                        id,
                        name,
                        view_cnt: 0,
                        groups,
                    });
                }
                if !built.is_empty() {
                    // 叶子 →（大类, 分组）索引：拉列表时必须回传这两个参数，只传
                    // `category_no` 服务端会静默返回首页推荐流（分类混杂）。
                    let mut group_of = HashMap::new();
                    for t in &built {
                        for g in &t.groups {
                            for c in &g.categories {
                                group_of
                                    .entry(c.id.clone())
                                    .or_insert_with(|| (t.id.clone(), g.id.clone()));
                            }
                        }
                    }
                    // 成人是三棵树共用的叶子，App 从 IRL 大类进（抓包
                    // `sub_theme_id=bora&group_id=adult`）；与 `game/adult` 是不同
                    // 房间集合，按 App 口径固定 bora。
                    if group_of.contains_key(SOOP_ADULT_CATE) {
                        group_of.insert(SOOP_ADULT_CATE.into(), ("bora".into(), "adult".into()));
                    }
                    let mut guard = categories_cache().lock().await;
                    *guard = Some(CategoriesEntry {
                        at: vigilrec_config::clock::mono(),
                        themes: built.clone(),
                        group_of,
                    });
                }
                built
            }
        };
        apply_counts(&mut out, &category_counts(ctx).await);
        Ok(out)
    }

    /// 叶子分类所属的（大类, 分组）；缓存没命中时先构建分类树再查一次。
    async fn category_group(ctx: &AdapterCtx, cate: &str) -> Option<(String, String)> {
        let hit = {
            let guard = categories_cache().lock().await;
            guard.as_ref().and_then(|e| {
                (e.at.elapsed() <= CATEGORIES_TTL)
                    .then(|| e.group_of.get(cate).cloned())
                    .flatten()
            })
        };
        if hit.is_some() {
            return hit;
        }
        Soop::categories(ctx).await.ok()?;
        let guard = categories_cache().lock().await;
        guard.as_ref()?.group_of.get(cate).cloned()
    }

    /// 拉某分类的在线房间（`POST https://api.m.sooplive.com/broad/a/all`）。
    ///
    /// `tab` 形如 `<category_no>` 或 `<category_no>:<order>`；`order` ∈
    /// {`view_cnt`（观看量）, `broad_start`（最新开播）}，缺省按观看量。
    /// 成人 `category_no=00300000` 走同一接口（sch 的 `categoryContentsList`
    /// 对成人恒 0 房，已弃用）。上游固定 20 条/页，按 `current_page` 翻页。
    ///
    /// **必须带 `sub_theme_id` + `group_id`**：这两个值从分类树索引里查（同一
    /// 分类号在树里有明确归属）。只传 `category_no` 时服务端不报错，而是静默
    /// 返回首页推荐流——表现为「游戏分类里混着别的分类和 19+ 房间」。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim();
        let (cate, order) = match tab.split_once(':') {
            Some((c, o)) => (c, o),
            None => (tab, "view_cnt"),
        };
        let cate = cate.trim();
        if cate.is_empty() {
            return Err(SourceError::Unsupported("soop 分类为空".into()));
        }
        let order = match order.trim() {
            "broad_start" => "broad_start",
            _ => "view_cnt",
        };
        let limit = limit.clamp(1, 100);
        let (theme_id, group_id) = match Soop::category_group(ctx, cate).await {
            Some(pair) => pair,
            // 未知分类绝不「降级成首页推荐流」：服务端只传 `category_no` 不报错，
            // 而是回各类混杂的首页流（登录态下还混 19+），看起来像分类筛选坏了。
            None => {
                return Err(SourceError::Unsupported(format!(
                    "soop 未知分类 {cate}：不在分类树内，拒绝退化成首页推荐流"
                )))
            }
        };
        // 上游固定 20 条/页：按 offset 定位起始页，必要时连翻多页凑够 limit。
        const PER_PAGE: u32 = 20;
        let first_page = offset / PER_PAGE + 1;
        let mut skip = (offset % PER_PAGE) as usize;
        let mut rooms: Vec<RoomSummary> = Vec::new();
        let mut more = false;
        // 防呆上限：limit≤100，正常最多 6 页。
        for page in (first_page..).take(12) {
            let page_rooms = fetch_list_page(ctx, cate, order, &theme_id, &group_id, page).await?;
            if page_rooms.is_empty() {
                more = false;
                break;
            }
            rooms.extend(page_rooms.into_iter().skip(skip));
            skip = 0;
            // 上游每页条数会在 19/20 间波动（不是「最后一页」信号），只有空页才是结束。
            more = true;
            if rooms.len() as u32 >= limit {
                break;
            }
        }
        rooms.truncate(limit as usize);
        // 上游无 total 字段：用「已取条数 + 一页余量」近似，够前端判断还有没有下一页。
        let total = offset as u64 + rooms.len() as u64 + if more { limit as u64 } else { 0 };
        Ok((rooms, total))
    }
}

/// 取响应里 `content_type=="live"` 组的 `contents[]`。
fn live_contents(j: &serde_json::Value) -> Vec<serde_json::Value> {
    j.get("data")
        .and_then(|d| d.get("groups"))
        .and_then(|v| v.as_array())
        .and_then(|gs| {
            gs.iter()
                .find(|g| g.get("content_type").and_then(|v| v.as_str()) == Some("live"))
        })
        .and_then(|g| g.get("contents"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// 单条直播 → `RoomSummary`（对齐 `/broad/a/{themeId}` 的 live 字段）。
fn to_room(c: &serde_json::Value) -> Option<RoomSummary> {
    let broad_no = int_str(c, "broad_no");
    let uid = str_of(c, "user_id");
    if uid.is_empty() && broad_no.is_empty() {
        return None;
    }
    let thumb = str_of(c, "thumbnail");
    let is_pw = c.get("is_password").and_then(|v| v.as_i64()).unwrap_or(0) == 1;
    let grade = c.get("grade").and_then(|v| v.as_i64()).unwrap_or(0);
    // 成人判据：`grade==19`，或缩略图 URL 带 `?19`（APK 19+ 封面标记）。
    let adult = grade == 19 || thumb.contains("?19");
    let id = if uid.is_empty() {
        broad_no
    } else {
        uid.clone()
    };
    // 标题：`Accept-Language: zh-CN` 下服务端另给 `broad_title_translate`（中文译文），
    // 原 `title` 是主播写的韩文；优先中文，缺失回退原文。
    let zh_title = str_of(c, "broad_title_translate");
    let title = if zh_title.is_empty() {
        str_of(c, "title")
    } else {
        zh_title
    };
    Some(RoomSummary {
        id,
        name: str_of(c, "user_nick"),
        title,
        cover: if thumb.is_empty() { None } else { Some(thumb) },
        url: format!("{HOST_DEFAULT}/{uid}"),
        viewers: c.get("view_cnt").and_then(json_u64).unwrap_or(0),
        status: if is_pw {
            "private".into()
        } else {
            "public".into()
        },
        online: true,
        adult,
        promoted: false,
    })
}

/// 读字符串字段（缺失/非字符串回空串）。
fn str_of(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// 读整数字符串字段（数字或字符串都接受）。
fn int_str(v: &serde_json::Value, key: &str) -> String {
    match v.get(key) {
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// 数字或数字字符串统一转 `u64`。
fn json_u64(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        Some(n)
    } else {
        v.as_str().and_then(|s| s.trim().parse::<u64>().ok())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_room_forms() {
        assert_eq!(
            room_id("sook13888").unwrap(),
            ("sook13888".into(), String::new(), false, String::new())
        );
        assert_eq!(
            room_id("https://play.sooplive.com/sook13888").unwrap(),
            ("sook13888".into(), String::new(), false, String::new())
        );
        assert_eq!(
            room_id("https://play.sooplive.com/sook13888/297557133").unwrap(),
            ("sook13888".into(), "297557133".into(), false, String::new())
        );
        // 下播重定向形态。
        assert_eq!(
            room_id("https://play.sooplive.com/sook13888/null").unwrap(),
            ("sook13888".into(), String::new(), true, String::new())
        );
        // 密码房：?pwd= 查询参数。
        assert_eq!(
            room_id("https://play.sooplive.com/sook13888?pwd=1234").unwrap(),
            ("sook13888".into(), String::new(), false, "1234".into())
        );
        assert!(room_id("").is_err());
        assert!(room_id("https://play.sooplive.com/").is_err());
    }

    #[test]
    fn parses_page_broad_no() {
        assert_eq!(
            parse_broad_no("var a=1; window.nBroadNo = 297557133;"),
            ("297557133".into(), true)
        );
        // 明确下播：null。
        assert_eq!(
            parse_broad_no("window.nBroadNo = null;"),
            (String::new(), true)
        );
        // 字段缺失：未知。
        assert_eq!(parse_broad_no("window.foo = 1;"), (String::new(), false));
    }

    #[test]
    fn parses_window_strings() {
        let body = r#"window.szBroadTitle = '안녕하세요 방송';
        window.szBjNick = "sook\'s nick";
        window.szBroadThumPath = '//liveimg.sooplive.com/m/297557133?x=1';"#;
        assert_eq!(parse_window_string(body, "szBroadTitle"), "안녕하세요 방송");
        assert_eq!(parse_window_string(body, "szBjNick"), "sook's nick");
        assert_eq!(
            normalize_thumb(&parse_window_string(body, "szBroadThumPath")).unwrap(),
            "https://liveimg.sooplive.com/m/297557133"
        );
        // 上游随机 query 每次探测都会变：归一后必须得到同一个稳定封面 URL。
        assert_eq!(
            normalize_thumb("//liveimg.sooplive.com/m/299370083?269").unwrap(),
            normalize_thumb("//liveimg.sooplive.com/m/299370083?493").unwrap()
        );
        // 下播占位图不用。
        assert_eq!(
            normalize_thumb("//liveimg.sooplive.com/blind_background.svg"),
            None
        );
        assert_eq!(parse_window_string("nothing here", "szBjNick"), "");
    }

    #[test]
    fn merges_page_and_path_broad_no() {
        // 页面数字优先。
        assert_eq!(
            resolve_broad_no("111", "222", true, false),
            ("222".into(), true, false)
        );
        // 页面明确 null → 下播。
        assert_eq!(
            resolve_broad_no("111", "", true, false),
            (String::new(), false, true)
        );
        // 页面缺失 → 回退路径。
        assert_eq!(
            resolve_broad_no("111", "", false, false),
            ("111".into(), true, false)
        );
        // 路径 null → 下播。
        assert_eq!(
            resolve_broad_no("", "", false, true),
            (String::new(), false, true)
        );
        // 两者都无 → 未知。
        assert_eq!(
            resolve_broad_no("", "", false, false),
            (String::new(), false, false)
        );
    }

    #[test]
    fn maps_cdn_type() {
        assert_eq!(map_cdn_type("gs_cdn"), "gs_cdn_pc_web");
        assert_eq!(map_cdn_type("gcp_cdn"), "gcp_cdn");
        assert_eq!(map_cdn_type("lg_cdn"), "lg_cdn_pc_web");
        assert_eq!(map_cdn_type("other_cdn"), "other_cdn");
    }

    #[test]
    fn builds_broad_key() {
        assert_eq!(
            build_broad_key("297557133", "hd"),
            "297557133-common-hd-hls"
        );
    }

    #[test]
    fn sorts_and_selects_presets() {
        let presets = vec![
            Preset {
                label: "low".into(),
                name: "sd".into(),
                height: 360,
                bps: 800,
            },
            Preset {
                label: "high".into(),
                name: "hd".into(),
                height: 1080,
                bps: 4000,
            },
            Preset {
                label: "auto".into(),
                name: "auto".into(),
                height: 0,
                bps: 0,
            },
        ];
        let sorted = sort_presets(presets);
        assert_eq!(sorted.len(), 2, "auto 档必须过滤");
        assert_eq!(sorted[0].name, "hd", "按高度降序");
        // 0 = 最高档。
        assert_eq!(select_preset(&sorted, 0).unwrap().name, "hd");
        // 就近：720 → 1080 与 360 等距，取更高。
        assert_eq!(select_preset(&sorted, 720).unwrap().name, "hd");
        // 就近：500 → 360。
        assert_eq!(select_preset(&sorted, 500).unwrap().name, "sd");
    }

    #[test]
    fn maps_result_to_status() {
        assert_eq!(
            status_for_result(RESULT_LOGIN, false),
            LiveStatus::AuthRequired
        );
        assert_eq!(status_for_result(RESULT_EMPTY, false), LiveStatus::Offline);
        assert_eq!(
            status_for_result(RESULT_BLOCK, false),
            LiveStatus::Restricted
        );
        assert_eq!(status_for_result(-99, true), LiveStatus::Private);
        assert_eq!(status_for_result(-99, false), LiveStatus::Unknown);
    }

    #[test]
    fn appends_aid_correctly() {
        assert_eq!(
            with_aid("https://cdn.example/live.m3u8", "A1"),
            "https://cdn.example/live.m3u8?aid=A1"
        );
        assert_eq!(
            with_aid("https://cdn.example/live.m3u8?x=1", "A1"),
            "https://cdn.example/live.m3u8?x=1&aid=A1"
        );
    }

    #[test]
    fn builds_api_form() {
        let f = api_form("ch", "123", "", "live", "");
        assert!(f.contains(&("type", "live")));
        assert!(!f.iter().any(|(k, _)| *k == "quality"));
        let f = api_form("ch", "123", "pw", "aid", "hd");
        assert!(f.contains(&("type", "aid")));
        assert!(f.contains(&("quality", "hd")));
        assert!(f.contains(&("pwd", "pw")));
    }
}
