//! baoyu 适配器（对齐 06§6.2）。
//!
//! 鲍鱼盒子（聚合平台）适配器。私有平台无第三方参考，行为真源为
//! refs/girlcams/app/internal/live/{baoyu_client.go,sites/baoyu.go}（按最标准 Rust 方案重写，
//! 不照抄代码结构，但接口路径/参数/加密/分派逻辑逐字节对齐）。
//!
//! URL 约定：`baoyu://{plat_id}/{room_id}`。
//!
//! 取流分派（按 plat_id）：
//! - 474 密语 / 475 Swag → encrypt_ext 直给 Agora token（string_uid=474）
//! - 449 半糖 → Agora RTC（real_room_id=channel，token 由 kiwi 游客身份现场签发并缓存）
//! - 383 小妲己 → getPrivateLimit 取 FLV 直链，失败回退通用 play_url
//! - 440 番茄等 → HLS AES-128 自定义密文 key（本适配器挂 `key_decoder`）
//! - 其它 → play_url 后缀 .flv / .m3u8 透传
//!
//! 登录态（关键约束）：会员重复登录会顶掉旧 token（旧 token 用报 1035），
//! detail 高频请求触发 1003 观看次数不足。因此 token 必须持久化复用：
//! 统一走 `vigilrec_net::TokenManager`（单属主 + 单飞 + 磁盘 `data/secrets/tokens/` 0600），
//! 进程重启先读盘，未过期直接复用；服务端报 1035 时 `invalidate` 后强制重登。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::list_cache::ListCache;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, VariantPolicy,
    WebRtcPlan,
};

use super::baoyu_crypto as bc;

/// baoyu 适配器。
pub struct Baoyu;

/// 具体子平台 ID 常量。
const PLAT_XIAODAJI: i64 = 383; // 小妲己：getPrivateLimit FLV
/// 半糖：Agora（channel=real_room_id）。公开给 httpd 侧「封面名字索引」实时搜 449 兜底用。
pub const PLAT_BANTANG: i64 = 449;
const PLAT_MIYU: i64 = 474; // 密语：Agora encrypt_ext 直给（string_uid）
/// Hot51：RTMP 源站，CDN 有地区白名单——需走代理这一事实由部署配置
/// （`sub_proxies: {'473': true}`）表达，代码不硬编；常量供文档注释与测试引用。
#[cfg(test)]
const PLAT_HOT51: i64 = 473;
const PLAT_SWAG: i64 = 475; // Swag：Agora encrypt_ext 直给

const BAOYU_UA_STREAM: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15";

/// 解析 `baoyu://plat_id/room_id`。
pub fn parse_baoyu_url(url: &str) -> Result<(i64, String), SourceError> {
    let s = url.trim();
    let rest = s.strip_prefix("baoyu://").unwrap_or(s);
    let parts: Vec<&str> = rest.splitn(2, '/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(SourceError::Unsupported(format!(
            "baoyu URL 需 baoyu://plat/room: {url}"
        )));
    }
    let plat: i64 = parts[0]
        .parse()
        .map_err(|_| SourceError::Unsupported("plat_id 非数字".into()))?;
    Ok((plat, parts[1].to_string()))
}

// ===== 业务接口响应（解密后 JSON）=====

#[derive(Debug, Default, Deserialize)]
struct ByResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<serde_json::Value>,
    #[serde(default)]
    msg: String,
}

impl ByResp {
    fn code_of(&self) -> i64 {
        self.code
    }
}

/// room/detail 的 data 字段（松散 JSON，按需取）。
#[derive(Debug, Default)]
struct RoomDetail {
    play_url: String,
    real_room_id: String,
    current_room_id: String,
    /// 房间类型（App 原生枚举）：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级。
    room_type: i64,
    encrypt_ext: Option<serde_json::Value>,
}

impl RoomDetail {
    fn from_value(v: &serde_json::Value) -> Self {
        let get = |k: &str| -> String { str_of(v.get(k)) };
        Self {
            play_url: get("play_url"),
            real_room_id: get("real_room_id"),
            current_room_id: get("current_room_id"),
            room_type: int_of(v.get("type")).unwrap_or(0),
            encrypt_ext: v.get("encrypt_ext").filter(|e| !e.is_null()).cloned(),
        }
    }
    fn room_id(&self) -> String {
        if !self.real_room_id.is_empty() {
            self.real_room_id.clone()
        } else {
            self.current_room_id.clone()
        }
    }
}

/// JSON 值 → 字符串（对齐 Go str2：string/数字/bool 都转）。
/// 取整数，兼容 `"4306222"` 与 `4306222` 两种形态。
///
/// 鲍鱼接口同一字段在不同端点里类型不一致（子平台 `id` 是数字，房间 `id` 是字符串），
/// 只认一种就会静默拿到 0。实现收敛到共享件 [`crate::jsonx`]（C7）。
fn int_of(v: Option<&serde_json::Value>) -> Option<i64> {
    crate::jsonx::as_i64(v)
}

fn str_of(v: Option<&serde_json::Value>) -> String {
    crate::jsonx::as_string(v)
}

// ===== 登录态（委托 vigilrec_net::TokenManager）=====

/// 进程级 TokenManager（`data/secrets/tokens/`，0600，原子写）。
///
/// 单属主：全进程一份，按账号键分槽。**不要**在这里再套一层缓存——重复的
/// 缓存层会绕过单飞，并发请求各自登录把前一个 token 顶掉（1035 的根因）。
fn tokens() -> &'static vigilrec_net::TokenManager {
    static M: std::sync::OnceLock<vigilrec_net::TokenManager> = std::sync::OnceLock::new();
    M.get_or_init(|| vigilrec_net::TokenManager::new("data/secrets/tokens"))
}

/// 槽位键：会员按用户名分槽，未配凭据 / 显式选了游客走 `guest` 槽（游客 token
/// 与会员 token 寿命差 12 倍，混用会让游客 token 把会员 token 顶掉）。
///
/// **显式选择优先**：用户点过「游客登录」后，业务请求改用游客 token——否则
/// 按钮只是写了一份没人用的 token，界面与身份都不变（点击像没反应）。
fn account_key(ctx: &AdapterCtx) -> String {
    account_key_with(ctx, guest_active(ctx))
}

/// 纯函数形态（便于单测显式选择，不依赖全局状态）。
fn account_key_with(ctx: &AdapterCtx, guest: bool) -> String {
    if guest {
        return GUEST_SLOT.to_string();
    }
    member_key(ctx).unwrap_or_else(|| GUEST_SLOT.to_string())
}

/// 会员槽键：只在配了用户名时存在（未配账号没有会员身份）。
fn member_key(ctx: &AdapterCtx) -> Option<String> {
    ctx.platform_cfg()
        .map(|c| c.username.trim().to_string())
        .filter(|u| !u.is_empty())
        .map(|u| format!("baoyu-{u}"))
}

/// 用户显式选择的身份（点「账号登录」/「游客登录」决定）。
///
/// 持久化在 `config.yml` 的 `platforms_cfg.baoyu.extra.active_identity`
/// （`member` / `guest`），进程重启后保持；缺省（未写）按默认：配了账号走
/// 会员槽，否则游客槽。token 本身仍由 `data/secrets/tokens/` 持久化。
fn selected_guest(ctx: &AdapterCtx) -> bool {
    ctx.platform_cfg()
        .and_then(|c| c.active_identity())
        .is_some_and(|v| v.eq_ignore_ascii_case("guest"))
}

/// 进程级「账号非会员额度用尽 → 自动切游客」标志。
///
/// 账号登录但未开通会员时观看次数有上限，归 0（服务端 1003）后自动改走游客
/// 身份（游客 3 次额度、用尽继续换新游客号无限循环）。重新点「账号登录」
/// 成功（[`Baoyu::login_now`]）会清除该标志切回账号身份。
fn auto_guest_flag() -> &'static AtomicBool {
    static F: AtomicBool = AtomicBool::new(false);
    &F
}

/// 当前是否走游客身份：显式选择游客，或非会员账号额度用尽自动降级。
fn guest_active(ctx: &AdapterCtx) -> bool {
    selected_guest(ctx) || auto_guest_flag().load(Ordering::Relaxed)
}

fn now_ms() -> i64 {
    vigilrec_net::now_ms()
}

fn norm_token(t: &str) -> String {
    let t = t.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.to_lowercase().starts_with("bearer ") {
        t.to_string()
    } else {
        format!("bearer {t}")
    }
}

/// 兜底寿命（服务端没给 `expires_in` 时用）：会员 6h、游客 30min。
const MEMBER_TOKEN_FALLBACK_MS: i64 = 6 * 3600 * 1000;
const GUEST_TOKEN_FALLBACK_MS: i64 = 30 * 60 * 1000;

/// token 过期时刻：优先服务端 `data.expires_in`（秒；实测 51840000 = 600 天），
/// 字段缺失/非法才回落兜底值。
///
/// 写死 30min 会让游客 token 每半小时在本地过期 → 下次请求静默重新
/// `tourist_login` 并现造新 `device_id`（新游客号）：绕过 1003 换号计数、
/// 让「换号 N 次 / 剩余 N 次」失真，还多打登录接口。服务端提前作废由 1035
/// 分支 `invalidate` 后强制重登兜底。
fn token_expires_at_ms(expires_in: Option<&serde_json::Value>, fallback_ms: i64) -> i64 {
    let secs = int_of(expires_in).unwrap_or(0);
    if secs > 0 {
        now_ms().saturating_add(secs.saturating_mul(1000))
    } else {
        now_ms().saturating_add(fallback_ms)
    }
}

/// 取可用业务 token（`TokenRecord.token` 已带 `bearer ` 前缀）。
///
/// - `force=true` 且刚刷新过：`TokenManager` 直接返回上一份（防连点顶号）。
/// - 服务端明确拒绝（1035）时先 `invalidate_baoyu_token` 再 `force`。
async fn baoyu_token(
    ctx: &AdapterCtx,
    force: bool,
) -> Result<vigilrec_net::TokenRecord, SourceError> {
    let account = account_key(ctx);
    let (user, pass) = ctx
        .platform_cfg()
        .map(|c| (c.username.trim().to_string(), c.password.clone()))
        .unwrap_or_default();
    // 游客模式（显式选择或压根没配账号）下刷新只走游客登录，避免把会员
    // token 写进 `baoyu-guest` 槽。
    let guest_mode = guest_active(ctx) || member_key(ctx).is_none();
    // 登录/游客态是平台接口，走 api 腿（不是 cdn 腿）。
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    // 接口域名在闭包外算好：`AdapterCtx` 不能跨 await 移进 'static 闭包。
    let host = by_host(ctx);
    let refresh: vigilrec_net::RefreshFn = std::sync::Arc::new(move || {
        let http = http.clone();
        let host = host.clone();
        let user = user.clone();
        let pass = pass.clone();
        Box::pin(async move {
            // TokenManager 只在缺 token / 过期 / 1035 失效后才会调这个闭包，
            // 所以这里就是「真的发生了一次刷新」的语义点，不是每次业务请求。
            vigilrec_config::metrics::global().record_token_refresh();
            if !guest_mode && !user.is_empty() && !pass.is_empty() {
                match login(&http, &host, &user, &pass).await {
                    Ok(rec) => return Ok(rec),
                    // 会员登录失败仍走游客兜底：能看多少算多少，好过整条断。
                    // 但游客 token 绝不能落进会员槽（会顶掉会员身份，且 token_state
                    // 的 member 判据失真）：落到 GUEST_SLOT 并把当前身份切到游客，
                    // 会员 token 仍在原槽可切回。
                    Err(e) => {
                        tracing::warn!(platform = "baoyu", error = %e, "会员登录失败，回退游客");
                        // 会员登录失败仍走游客兜底：能看多少算多少，好过整条断。
                        // 身份选择以 `config.yml` 的 active_identity 为准，这里只把
                        // 游客 token 同时写入游客槽并返回给当前槽位使用（extra.member
                        // =false，token_state 不会误判成会员；重启后显式选择仍保留）。
                        if let Ok(rec) = guest_login(&http, &host).await {
                            tokens().store(GUEST_SLOT, rec).await;
                            // 不能把游客 token 当 Ok 返回给 get_or_refresh：它会写进
                            // 会员槽（st.record），把会员 token 顶掉。返回 Err，由
                            // `baoyu_token` 的 Err 分支去 GUEST_SLOT 兜底。
                            return Err(vigilrec_net::TokenError::Refresh(
                                "会员登录失败，已回退游客".into(),
                            ));
                        }
                    }
                }
            }
            guest_login(&http, &host)
                .await
                .map_err(|e| vigilrec_net::TokenError::Refresh(e.to_string()))
        })
    });
    match tokens().get_or_refresh(&account, force, refresh).await {
        Ok(rec) => Ok(rec),
        Err(e) => {
            // 会员登录失败时刷新闭包已把游客 token 落到 GUEST_SLOT（绝不写会员槽）。
            // 这里读游客槽兜底：能看多少算多少，好过整条断。
            if let Some(rec) = tokens().peek(GUEST_SLOT).await {
                if rec.is_usable(vigilrec_net::now_ms()) {
                    return Ok(rec);
                }
            }
            Err(SourceError::Auth(format!("baoyu 登录失败: {e}")))
        }
    }
}

/// 作废当前槽位（1035 时调用，允许立即重登）。
async fn invalidate_baoyu_token(ctx: &AdapterCtx) {
    tokens().invalidate(&account_key(ctx)).await;
}

/// 当前是否游客模式（显式选了游客，或压根没配账号）。
/// 与 [`baoyu_token`] 内的 `guest_mode` 判断保持一致：自动换号只在游客模式下启用
/// （会员号免次、不应被自动换掉）。
fn baoyu_is_guest_mode(ctx: &AdapterCtx) -> bool {
    guest_active(ctx) || member_key(ctx).is_none()
}

/// 会员权益（`/api/my/profile` 的 `is_vip`）进程级缓存：`(token, 查询时刻 ms, 是否 VIP)`。
/// probe/resolve 每轮都要判房型门禁，不能每轮都打接口；60s TTL + token 变更即失效。
const VIP_CACHE_TTL_MS: i64 = 60_000;

static VIP_CACHE: OnceLock<Mutex<(String, i64, bool)>> = OnceLock::new();

fn vip_cache() -> &'static Mutex<(String, i64, bool)> {
    VIP_CACHE.get_or_init(|| Mutex::new((String::new(), 0, false)))
}

/// 当前是否有效会员（VIP 免次、不限房型）。
///
/// 游客 / 未登录 / 非会员账号一律 `false`（非会员账号即使账号登录也只可录普通房）。
/// 会员免次只看 `is_vip`，不把「账号已登录」误当会员放行。接口失败沿用上次
/// 同 token 的缓存值，避免网络抖动误伤会员。
async fn baoyu_is_vip(ctx: &AdapterCtx) -> bool {
    let Ok(st) = Baoyu::token_state(ctx).await else {
        return false;
    };
    if st.active != "member" {
        return false;
    }
    let Some(slot) = member_key(ctx) else {
        return false;
    };
    let Some(rec) = tokens().peek(&slot).await else {
        return false;
    };
    let now = now_ms();
    {
        let c = vip_cache().lock().unwrap_or_else(|e| e.into_inner());
        if c.0 == rec.token && now.saturating_sub(c.1) < VIP_CACHE_TTL_MS {
            return c.2;
        }
    }
    match Baoyu::account_profile(ctx, "member").await {
        Some(p) => {
            let mut c = vip_cache().lock().unwrap_or_else(|e| e.into_inner());
            *c = (rec.token.clone(), now, p.is_vip);
            p.is_vip
        }
        None => {
            let c = vip_cache().lock().unwrap_or_else(|e| e.into_inner());
            if c.0 == rec.token {
                c.2
            } else {
                false
            }
        }
    }
}

/// 在线房型 → 探测状态：会员不限全部按 Public；非会员仅 type=0（免费/普通）可播，
/// 其它房型按无权限的在线态返回（Ticket / PerMinute / Private），不让自动调度开录。
fn baoyu_room_status(live: bool, room_type: i64, non_member: bool) -> LiveStatus {
    if !live {
        return LiveStatus::Offline;
    }
    if !non_member || room_type <= 0 {
        return LiveStatus::Public;
    }
    match room_type {
        2 => LiveStatus::PerMinute,
        3 => LiveStatus::Private,
        _ => LiveStatus::Ticket,
    }
}

/// 用子平台房间列表里的一行组装探针结果（不调用 `room/detail`）。
fn baoyu_probe_from_list(plat: i64, rid: &str, it: &PlatRoomItem, non_member: bool) -> Probe {
    let mut name = it.name.trim().to_string();
    if name.is_empty() {
        name = format!("鲍鱼{plat}-{rid}");
    }
    let title = if it.title.trim().is_empty() {
        name.clone()
    } else {
        it.title.clone()
    };
    let cover = if it.cover.trim().is_empty() {
        None
    } else {
        Some(it.cover.clone())
    };
    Probe {
        status: baoyu_room_status(it.online, it.room_type, non_member),
        raw_status: None,
        flags: crate::types::ProbeFlags::NONE,
        title,
        streamer: name,
        cover,
        opaque: Some(ProbeData(serde_json::json!({
            "plat": plat, "rid": rid,
            crate::types::OPAQUE_PLAT_ROOM_TYPE: it.room_type,
        }))),
    }
}

/// 列表不可用/不完整时的探针结果：保留上次运行态，不猜离线、不回落 detail。
fn baoyu_probe_unknown(plat: i64, rid: &str) -> Probe {
    Probe {
        status: LiveStatus::Unknown,
        raw_status: None,
        flags: crate::types::ProbeFlags::NONE,
        title: String::new(),
        streamer: String::new(),
        cover: None,
        opaque: Some(ProbeData(serde_json::json!({
            "plat": plat, "rid": rid,
            crate::types::OPAQUE_PLAT_ROOM_TYPE: 0,
        }))),
    }
}

/// 1003 自动换号的频率闸（进程级软闸）。
///
/// 额度按账号（device_id 身份）计、游客每日 3 次（实测：换全新 device_id
/// 立即 3/3 满血，IP 不变——旧「按 IP 计、换号无效」是误判，见逆向档案
/// `02_APK整体破解.md:166`）。所以换号是有效恢复手段，闸的目的不是「省着换」，
/// 而是压登录频率：实测登录 <1s/次会超时/风控，**≥3s/次稳定**（连续 6 轮
/// 实测通过）。本工程换号路径天然慢于 3s（detail 缓存 4s + 平台探测预算
/// 串行），闸取 10s（≈3 倍安全余量）只挡「同一瞬间连环 1003 连换多个号」
/// 的极端情况；窗口内超限退避，等下一轮探测再试。
const RESWITCH_WINDOW_MS: i64 = 10_000;

static LAST_RESWITCH_MS: OnceLock<Mutex<i64>> = OnceLock::new();

fn last_reswitch_ms() -> &'static Mutex<i64> {
    LAST_RESWITCH_MS.get_or_init(|| Mutex::new(0))
}

/// 每个房间最近一次自动换号时刻：总换号次数不限，只防止同一房间频繁换号。
static LAST_RESWITCH_BY_ROOM: OnceLock<Mutex<BTreeMap<String, i64>>> = OnceLock::new();

fn last_reswitch_by_room() -> &'static Mutex<BTreeMap<String, i64>> {
    LAST_RESWITCH_BY_ROOM.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// 今日自动换号次数（按东八区自然日重置；进程级统计，重启归零）。
static RESWITCH_STATS: std::sync::OnceLock<std::sync::Mutex<(i64, u32)>> =
    std::sync::OnceLock::new();

fn reswitch_stats() -> &'static std::sync::Mutex<(i64, u32)> {
    RESWITCH_STATS.get_or_init(|| std::sync::Mutex::new((0, 0)))
}

fn local_day(now: i64) -> i64 {
    (now + 8 * 3600 * 1000) / 86_400_000
}

fn record_reswitch() {
    let mut st = reswitch_stats().lock().unwrap_or_else(|e| e.into_inner());
    let day = local_day(now_ms());
    if st.0 != day {
        *st = (day, 1);
    } else {
        st.1 = st.1.saturating_add(1);
    }
}

/// 今日已自动换号次数（东八区自然日）。
pub fn today_reswitch_count() -> u32 {
    let mut st = reswitch_stats().lock().unwrap_or_else(|e| e.into_inner());
    let day = local_day(now_ms());
    if st.0 != day {
        *st = (day, 0);
        0
    } else {
        st.1
    }
}

/// 尝试占一次换号名额：窗口内首次返回 true 并记账；窗口内重复请求返回 false。
/// 纯函数形态（注入 now 与上一个记账时刻）便于单测。
fn try_claim_reswitch(now: i64, last: i64, window_ms: i64) -> bool {
    now - last >= window_ms
}

fn claim_reswitch(ctx: &AdapterCtx) -> bool {
    let window_ms = reswitch_window_ms(ctx);
    let mut last = last_reswitch_ms().lock().unwrap_or_else(|e| e.into_inner());
    if try_claim_reswitch(now_ms(), *last, window_ms) {
        *last = now_ms();
        true
    } else {
        false
    }
}

/// 同房间换号间隔（毫秒）：总换号次数不限制，同一房间两次自动换号至少间隔
/// `rate_limit_sec`（默认 60s），避免单个房间反复烧新游客号。
fn room_reswitch_cooldown_ms(ctx: &AdapterCtx) -> i64 {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("rate_limit_sec"))
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .map(|secs| secs.saturating_mul(1000))
        .unwrap_or(DEFAULT_RATE_LIMIT_SECS as i64 * 1000)
}

/// 纯函数：全局频率闸 + 同房间冷却同时满足才允许换号。
fn try_claim_room_reswitch(
    now: i64,
    last_global: i64,
    last_room: i64,
    global_window_ms: i64,
    room_cooldown_ms: i64,
) -> bool {
    try_claim_reswitch(now, last_global, global_window_ms)
        && now.saturating_sub(last_room) >= room_cooldown_ms
}

/// 按房间key占一次换号名额（room_detail 用）：既受全局登录频率闸约束，
/// 又保证同一房间不在短时间反复换号。
fn claim_reswitch_room(ctx: &AdapterCtx, room_key: &str) -> bool {
    let window_ms = reswitch_window_ms(ctx);
    let cooldown_ms = room_reswitch_cooldown_ms(ctx);
    let now = now_ms();
    let mut last = last_reswitch_ms().lock().unwrap_or_else(|e| e.into_inner());
    let mut per_room = last_reswitch_by_room()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev_room = per_room.get(room_key).copied().unwrap_or(0);
    if !try_claim_room_reswitch(now, *last, prev_room, window_ms, cooldown_ms) {
        return false;
    }
    *last = now;
    per_room.insert(room_key.to_string(), now);
    // 只保留一天内的记录，避免房间多了地图无限增长。
    let cutoff = now.saturating_sub(24 * 3600 * 1000);
    per_room.retain(|_, at| *at >= cutoff);
    true
}

/// 游客自动换号开关：`platforms_cfg.baoyu.extra.guest_auto_reswitch`（缺省开启）。
fn guest_auto_reswitch(ctx: &AdapterCtx) -> bool {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("guest_auto_reswitch"))
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "off"
            )
        })
        .unwrap_or(true)
}

/// 非会员账号额度用尽（1003）→ 自动切游客身份（置进程级标志 + 清列表缓存，
/// 游客列表口径不同）。下次取 token 即走游客槽；点「账号登录」成功后清除。
async fn auto_switch_guest() {
    if auto_guest_flag().swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::info!(
        platform = "baoyu",
        "账号未开通会员且观看次数已用尽，自动切换游客登录"
    );
    plat_cache().clear().await;
    sub_platform_cache().clear().await;
}

/// 换号冷却窗口（毫秒）：`platforms_cfg.baoyu.extra.reswitch_window_sec`（缺省 10s）。
fn reswitch_window_ms(ctx: &AdapterCtx) -> i64 {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("reswitch_window_sec"))
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .map(|secs| secs.saturating_mul(1000))
        .unwrap_or(RESWITCH_WINDOW_MS)
}

// ===== 业务 API 调用（AES(body) + auth/once/ts，POST JSON 或 GET query）=====

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Get,
    Post,
}

/// 组签名参数：{version, auth, once, auth_timestamp_s, os, data}。
fn signed_params(biz_json: &str) -> Vec<(String, String)> {
    let ts = (now_ms() / 1000).to_string();
    vec![
        ("version".to_string(), bc::BY_VERSION.to_string()),
        ("auth".to_string(), bc::by_auth(&ts)),
        ("once".to_string(), bc::by_once()),
        ("auth_timestamp_s".to_string(), ts),
        ("os".to_string(), "android".to_string()),
        ("data".to_string(), bc::by_encrypt(biz_json)),
    ]
}

/// 调业务接口，返回解密后的 ByResp。重试 3 次（网络/解密/解析失败各重试）。
/// 出厂接口域名（与 `baoyu_crypto::BY_HOST` 同值，此处供能力矩阵与健康检查引用）。
pub const HOST_DEFAULT: &str = "https://103.44.236.131:8001";

/// 当前生效的接口域名（`platforms_cfg.baoyu.extra.host` 可覆盖）。
///
/// 聚合平台的接口是 `IP:端口`，换 IP 时靠改配置就行。留空回落出厂值。
fn by_host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

async fn call_api(
    http: &std::sync::Arc<dyn vigilrec_net::HttpClient>,
    host: &str,
    path: &str,
    biz_json: &str,
    token: &str,
    method: Method,
) -> Result<ByResp, SourceError> {
    let mut last = String::new();
    for attempt in 0..3 {
        let params = signed_params(biz_json);
        let headers = {
            let mut h = Vec::new();
            if !token.is_empty() {
                h.push(("authorization".to_string(), norm_token(token)));
            }
            h
        };
        let resp = if method == Method::Post {
            let mut body = serde_json::Map::new();
            for (k, v) in &params {
                body.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
            let bytes = serde_json::to_vec(&serde_json::Value::Object(body))
                .map_err(|e| SourceError::Upstream(format!("baoyu body: {e}")))?;
            let mut h = headers.clone();
            h.push(("content-type".into(), "application/json".into()));
            http.post(&format!("{host}{path}"), &h, bytes).await
        } else {
            let mut qs = String::new();
            for (i, (k, v)) in params.iter().enumerate() {
                if i > 0 {
                    qs.push('&');
                }
                qs.push_str(k);
                qs.push('=');
                qs.push_str(&urlencode(v));
            }
            let url = format!("{host}{path}?{qs}");
            http.get(&url, &headers).await
        };
        match resp {
            Ok(r) if r.is_success() => {
                let raw = String::from_utf8_lossy(&r.body).trim().to_string();
                match bc::by_decrypt_b64(&raw) {
                    Ok(dec) => match serde_json::from_str::<ByResp>(&dec) {
                        Ok(by) => return Ok(by),
                        Err(e) => last = format!("解析失败: {e}"),
                    },
                    Err(e) => last = format!("解密失败: {e}"),
                }
            }
            Ok(r) => last = format!("http {}", r.status),
            Err(e) => last = format!("网络: {e}"),
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
    Err(SourceError::Upstream(format!(
        "baoyu 接口失败 {path}: {last}"
    )))
}

/// 会员登录：POST /api/login，取 data.access_token 或 data.token。
async fn login(
    http: &std::sync::Arc<dyn vigilrec_net::HttpClient>,
    host: &str,
    mobile: &str,
    password: &str,
) -> Result<vigilrec_net::TokenRecord, SourceError> {
    let biz = serde_json::json!({
        "source": "android",
        "device": bc::gen_device_id(),
        "login_type": "mobile",
        "mobile": mobile,
        "password": password,
    })
    .to_string();
    let r = call_api(http, host, "/api/login", &biz, "", Method::Post).await?;
    let data = r.data.as_ref().and_then(|d| d.as_object());
    let tok = data
        .and_then(|d| {
            d.get("access_token")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            data.and_then(|d| {
                d.get("token")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
        })
        .unwrap_or_default();
    if tok.trim().is_empty() {
        return Err(SourceError::Auth("baoyu 会员登录未返回 token".into()));
    }
    // 寿命以服务端 expires_in 为准（缺失回落 6h）；服务端提前作废会报 1035，
    // 届时 invalidate 后重登。
    let expires_at_ms = token_expires_at_ms(
        data.and_then(|d| d.get("expires_in")),
        MEMBER_TOKEN_FALLBACK_MS,
    );
    Ok(
        vigilrec_net::TokenRecord::new(norm_token(&tok), expires_at_ms)
            .with_extra(serde_json::json!({ "member": true })),
    )
}

/// 游客登录：GET /api/tourist_login（对齐 APK `loginHttp.dart::touristLogin`）。
///
/// 真实请求体仅 3 字段：`{source:"android", pid:"0", device:<device_id 字符串>}`。
/// - method 必须 GET（POST → 1001 请传入平台标识）。
/// - `device` 是 device_id 字符串本身（`bc::gen_device_id()` = MD5(伪ID+imei) 32hex），
///   不是 JSON 对象；`pid` 是邀请码，无则 "0"。旧版发 `{device_id, device:{...},
///   machine_info, os_version}` 是错的（服务端宽容仍收，但非 App 行为，且换号语义不清）。
///
/// 每次刷新都会现造一个新 device_id → 服务端视作全新设备 → 新账号新额度（3 次/天）。
/// 这正是「游客登录后自动换号扩量」的底座：额度耗尽(1003)时调用方 invalidate 再 force
/// 刷新，即可拿到一个满血新号的 token。
async fn guest_login(
    http: &std::sync::Arc<dyn vigilrec_net::HttpClient>,
    host: &str,
) -> Result<vigilrec_net::TokenRecord, SourceError> {
    let dev_id = bc::gen_device_id();
    let biz = serde_json::json!({
        "source": "android",
        "pid": "0",
        "device": dev_id,
    })
    .to_string();
    let r = call_api(http, host, "/api/tourist_login", &biz, "", Method::Get).await?;
    let tok = r
        .data
        .as_ref()
        .and_then(|d| d.get("access_token").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    if tok.trim().is_empty() {
        return Err(SourceError::Auth("baoyu 游客登录未返回 token".into()));
    }
    // 寿命以服务端 expires_in 为准（实测 600 天；缺失回落 30min），到期靠
    // TokenManager 自动续。extra 记录本次使用的 device_id，便于排查/复现；
    // member=false 标识游客身份。
    let expires_at_ms = token_expires_at_ms(
        r.data.as_ref().and_then(|d| d.get("expires_in")),
        GUEST_TOKEN_FALLBACK_MS,
    );
    Ok(
        vigilrec_net::TokenRecord::new(norm_token(&tok), expires_at_ms)
            .with_extra(serde_json::json!({ "member": false, "device_id": dev_id })),
    )
}

// ===== room detail 短缓存（4s，减少探测轮询请求频率，降风控）=====

struct DetailCache {
    map: BTreeMap<String, (serde_json::Value, i64)>,
}
static DETAIL: std::sync::Mutex<Option<DetailCache>> = std::sync::Mutex::new(None);

fn detail_cache_get(key: &str) -> Option<serde_json::Value> {
    let mut g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.as_mut()?;
    let (v, exp) = c.map.get(key)?;
    if now_ms() < *exp {
        Some(v.clone())
    } else {
        // 过期项顺手删除：detail 缓存只增不删的话，长跑内存无界增长。
        c.map.remove(key);
        None
    }
}

fn detail_cache_put(key: &str, v: serde_json::Value) {
    let mut g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.get_or_insert_with(|| DetailCache {
        map: BTreeMap::new(),
    });
    // 写入时顺带修剪全部过期项（map 很小，O(n) 可忽略），防止被跳过的 key
    // （写过一次后不再有人读）永久滞留。
    let now = now_ms();
    c.map.retain(|_, (_, exp)| now < *exp);
    c.map.insert(key.to_string(), (v, now + 4000));
}

/// 取房间 detail data（带 token 失效 1035 自动重登一次 + 4s 短缓存）。
async fn room_detail(
    ctx: &AdapterCtx,
    plat: i64,
    room_id: &str,
) -> Result<serde_json::Value, SourceError> {
    let ckey = format!("{plat}/{room_id}");
    if let Some(v) = detail_cache_get(&ckey) {
        return Ok(v);
    }
    let biz = serde_json::json!({"id": room_id, "plat_id": plat}).to_string();
    let tok = baoyu_token(ctx, false).await?;
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let host = by_host(ctx);
    let mut r = call_api(
        &api,
        &host,
        "/api/live/room/detail",
        &biz,
        &tok.token,
        Method::Get,
    )
    .await?;
    // 1035 = 登录已失效（典型成因：另一处登录把这份 token 顶掉了）。
    // 必须先 invalidate 清掉最小刷新间隔，否则 force 会被节流挡住、拿到同一份死 token。
    if r.code_of() == 1035 {
        invalidate_baoyu_token(ctx).await;
        let tok2 = baoyu_token(ctx, true).await?;
        r = call_api(
            &api,
            &host,
            "/api/live/room/detail",
            &biz,
            &tok2.token,
            Method::Get,
        )
        .await?;
    }
    if !is_ok_code(r.code_of()) {
        // 房间记录已被平台回收（下播后删除/换房）时，detail 会明确说
        // 「record not found」「不存在」。这不是上游故障，等价于已下线，
        // 必须按 `Offline` 返回，否则调度会把它当成上游错误反复报警。
        if room_gone(&r) {
            return Err(SourceError::Offline);
        }
        // 未开播的房间：`room/detail` 稳定返回「获取数据失败:code != 200」。
        // 实测 475 同子平台：能推流的房间正常返回 `encrypt_ext`，未推流的房间
        // 持续该错误。这是「当前没有直播数据」，不是网络故障——按离线处理，
        // 否则面板会一直显示在线，并每轮重复尝试取流、刷软失败日志。
        if no_live_data(&r) {
            return Err(SourceError::Offline);
        }
        // 1003 观看次数不足：额度按【账号】计（room/detail 扣次数），换 IP 无效；
        // 换一个全新 device_id 的游客号即可拿新额度（见 docs 02 §5.3 实测）。
        // - 账号登录未开通会员：观看次数有上限，归 0（1003）→ 自动切游客登录
        //   （会员免次不会 1003，真 1003 即非会员额度用尽）；
        // - 游客登录：3 次额度用尽 → 换新游客号继续，无限循环（受频率闸约束：
        //   全局 10s 窗口 + 同房间 `rate_limit_sec` 冷却），被挡时退避等下一轮
        //   探测再换，不再把房间判死。
        if r.code_of() == 1003 && guest_auto_reswitch(ctx) {
            if !baoyu_is_guest_mode(ctx) {
                auto_switch_guest().await;
            }
            if !claim_reswitch_room(ctx, &ckey) {
                return Err(api_error(&r, rate_limit_backoff(ctx)));
            }
            invalidate_baoyu_token(ctx).await;
            if let Ok(tok2) = baoyu_token(ctx, true).await {
                record_reswitch();
                r = call_api(
                    &api,
                    &host,
                    "/api/live/room/detail",
                    &biz,
                    &tok2.token,
                    Method::Get,
                )
                .await?;
                if is_ok_code(r.code_of()) {
                    let data = r.data.unwrap_or(serde_json::Value::Null);
                    detail_cache_put(&ckey, data.clone());
                    return Ok(data);
                }
            }
            // 换号后仍 1003 / 换号失败 → 退避，下一轮探测继续换号（无限循环）。
            return Err(api_error(&r, rate_limit_backoff(ctx)));
        }
        return Err(api_error(&r, rate_limit_backoff(ctx)));
    }
    let data = r.data.unwrap_or(serde_json::Value::Null);
    detail_cache_put(&ckey, data.clone());
    Ok(data)
}

/// 鲍鱼业务成功码（对齐 girlscam `is_ok_code`）：`200` 与 `20000` 都算成功。
fn is_ok_code(code: i64) -> bool {
    matches!(code, 200 | 20000)
}

/// 观看次数不足（1003）的退避：读 `platforms_cfg.baoyu.extra.rate_limit_sec`，出厂 60s。
const DEFAULT_RATE_LIMIT_SECS: u64 = 60;

fn rate_limit_backoff(ctx: &AdapterCtx) -> std::time::Duration {
    let secs = ctx
        .platform_cfg()
        .and_then(|c| c.extra.get("rate_limit_sec"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RATE_LIMIT_SECS);
    std::time::Duration::from_secs(secs)
}

/// 把 `code!=成功` 的业务响应映射为 SourceError（对齐 girlscam `api_error`）：
/// `1003` 观看次数不足→RateLimited（带退避，不重登）；`1035` 登录失效→Auth；
/// `1002` 房间不存在→Upstream；msg 含「不存在」也判 Upstream；其余→Upstream。
///
/// 注意：`room/detail` 的调用点会**先**用 [`room_gone`] 拦掉「1002/record not found」
/// 并按 `Offline` 返回，所以这里的 1002 分支只对不判死的调用点（如列表）生效。
fn api_error(resp: &ByResp, backoff: std::time::Duration) -> SourceError {
    let code = resp.code_of();
    let msg = resp.msg.trim();
    let detail = if msg.is_empty() {
        format!("code={code}")
    } else {
        msg.to_string()
    };
    match code {
        1003 => SourceError::RateLimited {
            message: format!("鲍鱼盒子观看次数不足: {detail}"),
            retry_after: Some(backoff),
        },
        1035 => SourceError::Auth(format!("鲍鱼盒子登录已失效: {detail}")),
        1002 => SourceError::Upstream(format!("鲍鱼盒子房间不存在: {detail}")),
        _ if detail.contains("不存在") => {
            SourceError::Upstream(format!("鲍鱼盒子房间不存在: {detail}"))
        }
        _ => SourceError::Upstream(format!("鲍鱼盒子接口错误: {detail}")),
    }
}

/// 上游明确表示「房间记录不存在」。
///
/// 鲍鱼在主播下播后会回收房间记录，`room/detail` 返回
/// `获取数据失败:record not found`（或 `1002` / 含「不存在」）。这类响应
/// 与「上游取数失败」（如 `code != 200`）必须区分：前者是下线的终态事实，
/// 按离线处理；后者才该作为可重试的上游异常。
fn room_gone(resp: &ByResp) -> bool {
    if resp.code_of() == 1002 {
        return true;
    }
    let msg = resp.msg.to_lowercase();
    msg.contains("record not found")
        || msg.contains("not found")
        || msg.contains("not exist")
        || resp.msg.contains("不存在")
}

/// 平台明确表示「这个房间当前没有直播数据」。
///
/// `room/detail` 对未推流房间返回 `获取数据失败:code != 200`（实测 475：
/// 能推流的房间正常返回 `encrypt_ext`，未推流的房间持续该错误）。它既不是
/// 「房间不存在」（`room_gone`），也不是网络/5xx 故障，而是「当前无流」，
/// 按离线处理并继续正常轮询。
fn no_live_data(resp: &ByResp) -> bool {
    resp.msg.contains("获取数据失败")
}

// ===== 383 getPrivateLimit → FLV 直链 =====

/// 383 `getPrivateLimit` 的请求头（**不设 User-Agent**）。
///
/// `api.demoyf.top` 在 Cloudflare 后面：带 App 的 `okhttp/4.8.0` UA 会被 WAF
/// 直接返回 403 拦截页（2027-01-02 实测；同 URL 换浏览器 UA 即 200）。请求走
/// 的是指纹栈（api 腿是 wreq 模拟档），按 `crates/net/src/profile.rs` 的
/// 「指纹不分叉」不变量，这里不覆盖 UA，让客户端按模拟档给出与 TLS/H2 指纹
/// 同版本的 UA 和头序；手工塞旧 App UA 只会造成 UA 与指纹不一致，反而命中风控。
fn private_limit_headers(token: &str) -> Vec<(String, String)> {
    vec![
        ("X-Live-Butter2".into(), "knockknock".into()),
        ("X-Live-Pretty".into(), "spring".into()),
        ("x-accept-puzzle".into(), "cola,tiger,tiger2,panda".into()),
        ("Authorization".into(), format!("Bearer {}", token.trim())),
    ]
}

/// 调 reqUrl 得 base64 密文 → token 派生 key 解密 → data.stream.flv_pull_url。
///
/// 每个失败点都 `warn` 日志 + `record_layer_error(l1_sources, baoyu_383_flv_fallback)`：
/// 返回空串后调用方会回退通用 `play_url`（正确行为，回退不停录），但
/// `/metrics` 里 `vigilrec_layer_errors_total{code="baoyu_383_flv_fallback"}`
/// **恒升高**就说明 383 一直在走回退——解密或签名又坏了（历史上出过
/// AES-256/AES-128 用错导致恒回退的 bug，见归档 D1），能靠指标第一时间发现。
async fn private_limit_flv(ctx: &AdapterCtx, req_url: &str, token: &str) -> String {
    // 任一失败点都会走 `fallback`：记一次分层错误后返回空串（调用方回退 play_url）。
    // 宏吃完整 `tracing::warn!` 参数列表（字段=值, "msg"），透传给 warn 后统一计数。
    macro_rules! fallback {
        ($($arg:tt)*) => {{
            tracing::warn!($($arg)*);
            vigilrec_config::metrics::global().record_layer_error(
                "l1_sources",
                "baoyu_383_flv_fallback",
                true,
            );
            return String::new();
        }};
    }
    let headers = private_limit_headers(token);
    // getPrivateLimit 是控制面接口（签名 + token 都在 query/header 里），走 api 腿。
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let resp = match api.get(req_url, &headers).await {
        Ok(r) if r.status == 200 => r,
        Ok(r) => fallback!(status = r.status, "383 getPrivateLimit 返回非 200"),
        Err(e) => fallback!(error = %e, "383 getPrivateLimit 请求失败"),
    };
    let b64 = String::from_utf8_lossy(&resp.body).trim().to_string();
    let dec = match bc::by_decrypt_private_b64(&b64, token.trim()) {
        Ok(d) => d,
        Err(e) => fallback!(error = %e, "383 getPrivateLimit 解密失败"),
    };
    let j: serde_json::Value = match serde_json::from_str(&dec) {
        Ok(v) => v,
        Err(e) => fallback!(error = %e, "383 getPrivateLimit 解密结果非 JSON"),
    };
    if j.get("code").and_then(|c| c.as_i64()).unwrap_or(0) != 0 {
        fallback!(
            code = j.get("code").and_then(|c| c.as_i64()).unwrap_or(-1),
            msg = %j.get("msg").and_then(|m| m.as_str()).unwrap_or(""),
            "383 getPrivateLimit 业务码非 0"
        );
    }
    let stream = j
        .get("data")
        .and_then(|d| d.get("stream"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let flv = match stream.get("flv_pull_url") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
        Some(serde_json::Value::Object(m)) => ["high", "middle"]
            .iter()
            .find_map(|k| m.get(*k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
            .or_else(|| {
                m.values()
                    .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
            })
            .map_or_else(String::new, ToString::to_string),
        _ => stream
            .get("pull_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    if flv.is_empty() {
        // 主播下播/流已撤下的常态响应：接口仍回 code=0，但 data.stream 为空/无流信息。
        // 这不是解密/签名坏了（真故障的指标口径必须保持干净），只记 debug 后返回空串，
        // 由调用方回退通用 play_url / 按 Offline 收尾，不刷 WARN 也不涨 fallback 指标。
        let stream_empty = stream
            .as_object()
            .is_none_or(|m| m.is_empty() || m.values().all(serde_json::Value::is_null));
        if stream_empty {
            tracing::debug!("383 getPrivateLimit 未返回流信息（主播可能已下播）");
            return String::new();
        }
        fallback!("383 getPrivateLimit 未返回 flv_pull_url");
    }
    flv
}

/// 子平台条目（`/api/live/plat/list` 的 data.list 一项）。
///
/// 鲍鱼是聚合平台：一个会员账号下有几十个子平台（小妲己 383、番茄 440、半糖 449…），
/// 每个子平台有独立的房间号空间。前端要「选子平台 → 选房间」，所以这两个列表
/// 必须由后端代取——签名与 AES 加解密在 `baoyu_crypto` 里，前端不可能自己拼。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BaoyuSubPlatform {
    pub id: i64,
    pub name: String,
    pub channel: String,
    pub cover: String,
    pub room_count: i64,
}

/// 子平台下的房间（`/api/live/plat/detail` 的 data.room_list 一项）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BaoyuRoom {
    pub id: i64,
    pub room_id: i64,
    pub name: String,
    pub title: String,
    pub cover: String,
    pub online: bool,
    pub viewers: i64,
    /// 房间类型（App 原生枚举，服务端每个房间自带 `type` 字段）：
    /// 0 免费（不限/大厅）/ 1 门票 / 2 计时 / 3 密码 / 4 等级。
    pub room_type: i64,
    /// 是否付费房（多彩 `livePayType != 0`；其它平台恒 false）。
    pub paid: bool,
    /// 付费类型：0 免费 / 2 按场 / 4 按分钟（多彩；其它平台 0）。
    pub pay_type: i64,
    /// 展示价（多彩 = `liveFee / 2`，单位见 `pay_unit`；其它平台 0）。
    pub price: i64,
    /// 计价单位：`session`（鑽/场）/ `minute`（鑽/分钟）/ 空。
    pub pay_unit: String,
    /// 是否正在 PK（多彩 `battleId != 0`；其它平台恒 false）。
    pub in_pk: bool,
    /// PK 场次 id：同一场 PK 的两间房共享该值，0 表示不在 PK。
    pub pk_id: i64,
    /// 该房命中的频道名（多彩合并视图里可能有多个；单频道视图为空）。
    pub channels: Vec<String>,
    /// 是否真人直播房（多彩 `f28==2`）；搜索结果里未开播/非真人房为 false。
    pub live: bool,
    /// 房间所属频道 id（多彩 `menu_id`；合并视图拼房间 URL 用，其它平台 0）。
    pub menu: i64,
    /// 城市（多彩 `f5`，如「杭州市」；其它平台空串）。
    pub city: String,
    /// 第二张图（多彩 `f31` 竖版封面/侧脸，详情预览用；其它平台空串）。
    pub cover2: String,
}

/// 取业务 token 调接口；遇到 1035（登录失效）或游客 1003（观看次数不足）
/// 时自动处理一次再试。
///
/// 1035 → invalidate 后强制重登一次；1003 且游客模式 → 复用 [`claim_reswitch`]
/// 换号（invalidate → force 新游客 token）重试一次。此前 1003 换号只在
/// `room_detail` 里有，列表路径（子平台列表 / 房间列表）遇 1003 直接报错，
/// 游客额度用尽的体感就是「点添加房间就报上游限流」。
///
/// 抽出来是因为子平台列表/房间列表/detail 三处都要这套「失效重登」，
/// 各写一遍必然有一处忘了先 invalidate（那样 force 会被最小刷新间隔节流挡住，
/// 拿到同一份死 token，表现为「重登了但还是 1035」）。
async fn call_with_relogin<F, Fut, T>(ctx: &AdapterCtx, mut call: F) -> Result<T, SourceError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(ByResp, T), SourceError>>,
{
    let tok = baoyu_token(ctx, false).await?;
    let (mut r, mut out) = call(tok.token.clone()).await?;
    if r.code_of() == 1035 {
        invalidate_baoyu_token(ctx).await;
        let tok2 = baoyu_token(ctx, true).await?;
        (r, out) = call(tok2.token.clone()).await?;
    }
    // 1003（观看次数不足）：与 room_detail 同一套规则——账号未开通会员先自动
    // 切游客；游客身份 invalidate 当前槽 → force 刷新（新 device_id 走新游客
    // 登录）→ 新 token 重试一次；仍 1003 交给 api_error 退避，下一轮继续换。
    if r.code_of() == 1003 && guest_auto_reswitch(ctx) {
        if !baoyu_is_guest_mode(ctx) {
            auto_switch_guest().await;
        }
        if claim_reswitch(ctx) {
            invalidate_baoyu_token(ctx).await;
            if let Ok(tok2) = baoyu_token(ctx, true).await {
                record_reswitch();
                (r, out) = call(tok2.token.clone()).await?;
            }
        }
    }
    if !is_ok_code(r.code_of()) {
        return Err(api_error(&r, rate_limit_backoff(ctx)));
    }
    Ok(out)
}

/// 补齐子平台的房间数：`/api/live/plat/list` 的 `room_count` 不可靠。
///
/// 实测 `list` 里 `room_count` 会缺（青瑶 472 是 `null`，`plat_id` 字段甚至被塞了
/// 一段 SQL 注入串 `78/**/and(select+1)>0waitfor/**/delay'0:0:0'/**/`），前端直接
/// 拿它渲染就会出现「显示 0 间、点进去却有 81 间」。
///
/// `detail` 的 `data.room_count` 是可信的（服务端自己算的分页总数），而且
/// `page_size=1` 也能拿到同一个值，所以只对**缺数的子平台**补一次请求：
/// 列表里有几个缺就补几次，全都齐全时零额外请求。
async fn fill_missing_room_counts(
    ctx: &AdapterCtx,
    api: &std::sync::Arc<dyn vigilrec_net::HttpClient>,
    host: &str,
    out: &mut [BaoyuSubPlatform],
) {
    let missing: Vec<(usize, i64)> = out
        .iter()
        .enumerate()
        .filter(|(_, p)| p.room_count <= 0)
        .map(|(i, p)| (i, p.id))
        .collect();
    if missing.is_empty() {
        return;
    }
    // 各缺数子平台互不依赖：并发补，别串行把弹窗拖成 N 个 RTT。
    let results = futures::future::join_all(missing.iter().map(|(_, id)| {
        let api = api.clone();
        let host = host.to_string();
        async move {
            let biz = serde_json::json!({
                "id": id, "room_type": 0, "page": 1, "page_size": 1,
            })
            .to_string();
            call_with_relogin(ctx, |tok| {
                let api = api.clone();
                let host = host.clone();
                let biz = biz.clone();
                async move {
                    let r = call_api(
                        &api,
                        &host,
                        "/api/live/plat/detail",
                        &biz,
                        &tok,
                        Method::Get,
                    )
                    .await?;
                    let n = r
                        .data
                        .as_ref()
                        .and_then(|d| d.get("room_count"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    Ok((r, n))
                }
            })
            .await
        }
    }))
    .await;
    // 补数失败就保留 0：房间数只是列表上的展示值，为它让整个子平台列表失败不划算。
    for ((i, _), got) in missing.iter().zip(results) {
        if let Ok(n) = got {
            out[*i].room_count = n;
        }
    }
}

/// 子平台列表缓存 TTL：与房间列表同 30s（docs 04「列表刷新统一策略」）。
const SUB_PLATFORM_TTL: Duration = Duration::from_secs(30);

static SUB_PLATFORMS: OnceLock<ListCache<Vec<BaoyuSubPlatform>>> = OnceLock::new();

fn sub_platform_cache() -> &'static ListCache<Vec<BaoyuSubPlatform>> {
    SUB_PLATFORMS
        .get_or_init(|| ListCache::new(SUB_PLATFORM_TTL, crate::adapters::list_cache::MAX_STALE))
}

/// 子平台列表的回源实现（`sub_platforms` 的缓存体）。
async fn fetch_sub_platforms(ctx: &AdapterCtx) -> Result<Vec<BaoyuSubPlatform>, SourceError> {
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let host = by_host(ctx);
    let biz = serde_json::json!({"module": "live"}).to_string();
    let list = call_with_relogin(ctx, |tok| {
        let api = api.clone();
        let host = host.clone();
        let biz = biz.clone();
        async move {
            let r = call_api(&api, &host, "/api/live/plat/list", &biz, &tok, Method::Get).await?;
            let list = r
                .data
                .as_ref()
                .and_then(|d| d.get("list"))
                .and_then(|l| l.as_array())
                .cloned()
                .unwrap_or_default();
            Ok((r, list))
        }
    })
    .await?;
    let mut out: Vec<BaoyuSubPlatform> = list
        .iter()
        .map(|p| BaoyuSubPlatform {
            id: int_of(p.get("id")).unwrap_or(0),
            name: str_of(p.get("name")),
            channel: str_of(p.get("channel")),
            cover: str_of(p.get("cover")),
            room_count: int_of(p.get("room_count")).unwrap_or(0),
        })
        .collect();
    fill_missing_room_counts(ctx, &api, &host, &mut out).await;
    Ok(out)
}

impl Baoyu {
    /// 列出全部子平台（供平台弹窗的「子平台」下拉）。
    pub async fn sub_platforms(ctx: &AdapterCtx) -> Result<Vec<BaoyuSubPlatform>, SourceError> {
        sub_platform_cache()
            .get_or_load("all", || fetch_sub_platforms(ctx))
            .await
    }

    /// 拉某子平台的房间列表；`keyword` 非空时按主播名/标题兜底过滤。
    ///
    /// 服务端的 `keyword` 参数实测不生效（对齐参考实现
    /// `refs/girlcams/app/internal/live/sites/baoyu.go:511` 的兜底注释），
    /// 所以本地再过滤一次——不然用户搜「小」会拿到整页房间。
    /// 用半糖(449) 房间列表做「主播是否在线」的**外部判据**（多彩主播在线判定用）。
    ///
    /// 语义（老大拍板）：某个主播名在半糖 449 的**当前房间列表里出现 = 在线**，
    /// 不出现 = 离线。这比多彩自身的 `f28==2`（永远是真人房分类、下播也留着）
    /// 准得多——半糖列表只挂真在播的房间。
    ///
    /// 注意：**用的是「名字在不在列表里」这个存在性**，不是 `online` 字段
    /// （实测 449 的 `room_list[].online` 恒为 1，是伪字段，见 probe 注释）。
    ///
    /// 返回：
    /// - `Some(true)`：列表可用且含该名（在线）；
    /// - `Some(false)`：列表完整且不含该名（离线）；
    /// - `None`：列表拉取失败/不完整/无登录态，调用方应回退自身判据 + Agora 兜底。
    ///
    /// 走 `plat_room_cached` 同一份 30s 缓存，不会每个房间各拉一次全量列表。
    pub async fn bantang_has_name(ctx: &AdapterCtx, name: &str) -> Option<bool> {
        let want = name.trim();
        if want.is_empty() {
            return None;
        }
        // 用 449 的完整列表快照（与监控探测共用同一个统一缓存）。
        let key = PLAT_BANTANG.to_string();
        let (items, complete) = plat_cache()
            .get_or_load(&key, || fetch_plat_rooms(ctx, PLAT_BANTANG))
            .await
            .ok()?;
        // stale 快照（回源失败退回的旧数据）不做「离线」断言：旧列表漏掉
        // 新开播房间会误判 Some(false)。降级 None，调用方回退自身判据。
        let fresh = plat_cache().fresh(&key).await.is_some();
        let complete = complete && fresh;
        let verdict = bantang_name_verdict(&items, complete, want);
        tracing::debug!(
            want,
            total = items.len(),
            complete,
            verdict = ?verdict,
            "半糖 449 在线判据"
        );
        verdict
    }

    pub async fn sub_rooms(
        ctx: &AdapterCtx,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<BaoyuRoom>, SourceError> {
        // 统一缓存：弹窗拿到后 30s 内的监控探测直接复用这一份。
        let key = plat_id.to_string();
        let (items, _complete) = plat_cache()
            .get_or_load(&key, || fetch_plat_rooms(ctx, plat_id))
            .await?;
        let kw = keyword.trim().to_lowercase();
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            if !kw.is_empty()
                && !it.name.to_lowercase().contains(&kw)
                && !it.title.to_lowercase().contains(&kw)
            {
                continue;
            }
            out.push(BaoyuRoom {
                id: it.id,
                room_id: it.room_id,
                name: it.name,
                title: it.title,
                cover: it.cover,
                online: it.online,
                viewers: it.viewers,
                room_type: it.room_type,
                paid: false,
                pay_type: 0,
                price: 0,
                pay_unit: String::new(),
                in_pk: false,
                pk_id: 0,
                channels: Vec::new(),
                live: it.online,
                menu: 0,
                city: String::new(),
                cover2: String::new(),
            });
        }
        Ok(out)
    }

    /// 用当前保存的账号密码立即强制登录一次（供「账号登录」按钮）。
    ///
    /// 强制而不复用：用户点这个按钮的意图就是「验证我刚填的账号密码对不对」，
    /// 直接调 `login` 拿新 token 覆盖会员槽，不走 `TokenManager` 缓存。
    /// **不能先 `invalidate`**：当前身份可能是游客，`invalidate` 会按活跃槽
    /// 把游客 token 作废（切回游客还要重登）。
    pub async fn login_now(ctx: &AdapterCtx) -> Result<bool, SourceError> {
        let (user, pass) = ctx
            .platform_cfg()
            .map(|c| (c.username.trim().to_string(), c.password.clone()))
            .unwrap_or_default();
        if user.is_empty() || pass.is_empty() {
            return Err(SourceError::Auth("未填写账号或密码".into()));
        }
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let host = by_host(ctx);
        let rec = login(&http, &host, &user, &pass).await?;
        // 写回会员槽位，让后续请求直接复用这份刚验证过的 token；
        // 身份持久化（active_identity=member）由 HTTP 层在成功后写入 config.yml。
        let slot = member_key(ctx).ok_or_else(|| SourceError::Auth("未填写用户名".into()))?;
        tokens().store(&slot, rec).await;
        // 用户重新点「账号登录」成功 → 退出自动切游客状态，回到账号身份。
        auto_guest_flag().store(false, Ordering::Relaxed);
        // 身份变了，列表口径也变（游客看不到会员房），丢掉旧的整份列表快照。
        plat_cache().clear().await;
        sub_platform_cache().clear().await;
        Ok(true)
    }

    /// 强制走游客登录一次（供「游客登录」按钮）。
    ///
    /// 游客 token 写进 `baoyu-guest` 槽，会员 token 在 `baoyu-<用户名>` 槽，两者
    /// 互不覆盖；身份持久化（active_identity=guest）由 HTTP 层在成功后写入
    /// config.yml，重启后仍走游客；想切回会员点「账号登录」即可。
    ///
    /// 游客态的价值是「不填账号也能先看看有哪些子站」：`/api/tourist_login`
    /// 不需要凭据，但能看到的子平台通常不全、房间 detail 可能要求会员。
    pub async fn guest_login_now(ctx: &AdapterCtx) -> Result<bool, SourceError> {
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let host = by_host(ctx);
        let rec = guest_login(&http, &host).await?;
        tokens().store(GUEST_SLOT, rec).await;
        auto_guest_flag().store(false, Ordering::Relaxed);
        // 身份变了，列表口径也变，丢掉旧的整份列表快照。
        plat_cache().clear().await;
        sub_platform_cache().clear().await;
        Ok(true)
    }

    /// 当前 token 状态（给前端画「账号已登录 / 游客模式 / 未登录」；不判断平台侧会员权益是否有效）。
    ///
    /// 只看缓存不触发登录：这个方法是页面打开时调用的，自动登录会让「打开
    /// 弹窗」这个动作产生网络请求与顶号风险。`member` 判据是 token 里存的
    /// `extra.member`，而不是「配了账号密码」——填了错密码也是配了。
    ///
    /// `active` 尊重显式选择：点过「游客登录」就显示游客模式（会员 token 仍
    /// 保留在会员槽，随时可切回），否则会员优先。
    pub async fn token_state(ctx: &AdapterCtx) -> Result<TokenState, SourceError> {
        let member = match member_key(ctx) {
            Some(slot) => tokens().peek(&slot).await,
            None => None,
        };
        let guest = tokens().peek(GUEST_SLOT).await;
        let now = now_ms();
        // member 判据 = 未过期 **且** extra.member==true。只查过期的话，
        // 会员登录失败回退游客时误入会员槽的游客 token（若历史版本写入过）
        // 会被误显示为「账号已登录」。防御性校验，与注释口径一致。
        let member_ok = member.as_ref().is_some_and(|r| {
            r.is_usable(now)
                && r.extra
                    .as_ref()
                    .and_then(|e| e.get("member"))
                    .and_then(|v| v.as_bool())
                    == Some(true)
        });
        let guest_ok = guest.as_ref().is_some_and(|r| r.is_usable(now));
        let explicit_guest = guest_active(ctx);
        Ok(TokenState {
            member: member_ok,
            guest: guest_ok,
            active: if explicit_guest {
                if guest_ok {
                    "guest"
                } else if member_ok {
                    "member"
                } else {
                    "none"
                }
            } else if member_ok {
                "member"
            } else if guest_ok {
                "guest"
            } else {
                "none"
            },
            expires_at_ms: {
                let active_guest =
                    (explicit_guest && guest_ok) || (!explicit_guest && !member_ok && guest_ok);
                if active_guest {
                    guest.map(|r| r.expires_at_ms)
                } else {
                    member.map(|r| r.expires_at_ms)
                }
                .unwrap_or(0)
            },
        })
    }

    /// 读当前生效账号的会员/额度资料（`GET /api/my/profile`，对齐 APK `PersonalHttp::getPersonalInfo`）。
    ///
    /// 用当前生效身份对应的缓存 token（会员槽 / 游客槽）直接查，**不触发登录**：
    /// 调用方是打开平台详情时的 `account_state`，不能让「看一眼状态」产生登录/顶号。
    /// 无可用 token 或接口失败一律返回 `None`（附加信息，不阻断登录态快照）。
    pub async fn account_profile(ctx: &AdapterCtx, active: &str) -> Option<AccountProfile> {
        let slot = match active {
            "member" => member_key(ctx)?,
            "guest" => GUEST_SLOT.to_string(),
            _ => return None,
        };
        let rec = tokens().peek(&slot).await?;
        if !rec.is_usable(now_ms()) {
            return None;
        }
        let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let host = by_host(ctx);
        let r = call_api(
            &http,
            &host,
            "/api/my/profile",
            "{}",
            &rec.token,
            Method::Get,
        )
        .await
        .ok()?;
        if !is_ok_code(r.code_of()) {
            tracing::debug!(
                platform = "baoyu",
                code = r.code_of(),
                msg = %r.msg,
                "my/profile 账号资料查询失败"
            );
            return None;
        }
        Some(account_profile_from_data(r.data.as_ref()?))
    }
}

/// `/api/my/profile` 里「当前状态」展示要用的账号资料。
#[derive(Debug, Clone, Default)]
pub struct AccountProfile {
    /// VIP 到期时间原文（空 = 非会员/无到期时间）。
    pub expire_at: String,
    /// 剩余 VIP 天数（0 = 非会员/未知）。
    pub vip_days: i64,
    /// 是否 VIP（会员免次）。
    pub is_vip: bool,
    /// 剩余观影次数（服务端 `view_times`，即 day_views - used_views）。
    pub view_times: i64,
}

fn account_profile_from_data(v: &serde_json::Value) -> AccountProfile {
    AccountProfile {
        expire_at: str_of(v.get("vip_time")).trim().to_string(),
        vip_days: int_of(v.get("vip_days")).unwrap_or(0),
        is_vip: int_of(v.get("is_vip")).unwrap_or(0) != 0,
        view_times: int_of(v.get("view_times")).unwrap_or(0),
    }
}

/// 游客 token 的固定槽位。
///
/// 与 [`account_key`] 的 `baoyu-guest` 必须一致：那条路径在「没配账号」时
/// 也走这个槽，两处写同一个常量才不会出现「自动登录写了 A、按钮写了 B」。
const GUEST_SLOT: &str = "baoyu-guest";

/// 鲍鱼登录态快照。
#[derive(Debug, Clone, serde::Serialize)]
pub struct TokenState {
    /// 会员 token 是否有效。
    pub member: bool,
    /// 游客 token 是否有效。
    pub guest: bool,
    /// 当前生效的身份：`member` / `guest` / `none`。
    pub active: &'static str,
    /// 当前生效 token 的过期时刻（Unix 毫秒，0 = 未知）。
    pub expires_at_ms: i64,
}

/// 子平台房间列表缓存 TTL。
///
/// 鲍鱼 `/api/live/plat/detail` 一次返回整个子平台的 `room_list`（在线房间 +
/// `type` 房型），是探测的唯一数据源：30 秒一次就能覆盖该平台下所有监控房间，
/// 不再逐房间打 `/api/live/room/detail`（游客额度按次扣，且门票/付费房
/// detail 对游客直接 1003，逐个探测既烧额度又会触发无意义的换号）。
const PLAT_LIST_TTL: Duration = Duration::from_secs(30);

/// 子平台房间列表里的一行（只取探测需要的字段）。
#[derive(Debug, Clone)]
struct PlatRoomItem {
    id: i64,
    room_id: i64,
    name: String,
    title: String,
    cover: String,
    online: bool,
    viewers: i64,
    /// 房间类型：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级（App 原生枚举）。
    room_type: i64,
}

impl PlatRoomItem {
    fn from_value(m: &serde_json::Value) -> Option<Self> {
        let id = int_of(m.get("id"));
        let room_id = int_of(m.get("room_id")).filter(|v| *v != 0).or(id)?;
        let mut name = str_of(m.get("name"));
        let title = str_of(m.get("title"));
        if name.is_empty() {
            name = title.clone();
        }
        Some(Self {
            id: id.unwrap_or(room_id),
            room_id,
            name,
            title,
            cover: str_of(m.get("cover")),
            online: int_of(m.get("online")) == Some(1),
            viewers: int_of(m.get("view_count")).unwrap_or(0),
            room_type: int_of(m.get("type")).unwrap_or(0),
        })
    }
}

/// 子平台房间列表缓存（统一 [`crate::adapters::list_cache::ListCache`]）。
///
/// 值 `(items, complete)`；key 是 `plat_id`。30s 内直读，过期必回源（准第一），
/// 回源失败才退回 30 分钟内的旧快照（监控探测至少有状态），同平台并发单飞。
static PLAT_LISTS: OnceLock<ListCache<(Vec<PlatRoomItem>, bool)>> = OnceLock::new();

fn plat_cache() -> &'static ListCache<(Vec<PlatRoomItem>, bool)> {
    PLAT_LISTS.get_or_init(|| ListCache::new(PLAT_LIST_TTL, crate::adapters::list_cache::MAX_STALE))
}

/// 拉某子平台的完整房间列表（`room_list`，page_size=1000）。
///
/// 与 [`Baoyu::sub_rooms`] 共用同一份请求/解析，避免两处字段口径漂移。
async fn fetch_plat_rooms(
    ctx: &AdapterCtx,
    plat: i64,
) -> Result<(Vec<PlatRoomItem>, bool), SourceError> {
    let api = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let host = by_host(ctx);
    let biz = serde_json::json!({
        "id": plat, "room_type": 0, "page": 1, "page_size": 1000,
    })
    .to_string();
    // 这份列表是子平台下**所有**房间状态的唯一来源：一次失败不能让整平台
    // 退回逐房间慢探测（重启后个别房间要等十几秒才出状态就是这个原因）。
    // 先快速重试一次，仍失败才交给调用方回退。
    let mut tries = 0u8;
    let (list, room_count) = loop {
        let r = call_with_relogin(ctx, |tok| {
            let api = api.clone();
            let host = host.clone();
            let biz = biz.clone();
            async move {
                let r = call_api(
                    &api,
                    &host,
                    "/api/live/plat/detail",
                    &biz,
                    &tok,
                    Method::Get,
                )
                .await?;
                let (list, room_count) = r
                    .data
                    .as_ref()
                    .map(|d| {
                        (
                            d.get("room_list")
                                .and_then(|l| l.as_array())
                                .cloned()
                                .unwrap_or_default(),
                            int_of(d.get("room_count")),
                        )
                    })
                    .unwrap_or_default();
                Ok((r, (list, room_count)))
            }
        })
        .await;
        match r {
            Ok(v) => break v,
            // 限流/额度类错误（含 1003 退避）同一 token 再打还是一样，别再空等 300ms 重试。
            Err(e) if tries == 0 && !matches!(e, SourceError::RateLimited { .. }) => {
                tries = 1;
                tracing::debug!(plat, error = %e, "子平台列表请求失败，300ms 后重试");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Err(e) => return Err(e),
        }
    };
    let items: Vec<PlatRoomItem> = list.iter().filter_map(PlatRoomItem::from_value).collect();
    // 服务端返回的总数与本次拿到的条数一致才算完整；没有总数时以「不足一页」
    // 近似（page_size=1000，真实子平台远小于这个量级）。
    let complete = room_count.map_or(items.len() < 1000, |c| items.len() as i64 >= c);
    tracing::debug!(
        plat,
        items = items.len(),
        ?room_count,
        complete,
        "子平台房间列表"
    );
    Ok((items, complete))
}

/// 列表缓存查询结果。
enum CachedRoom {
    /// 列表里有这个房间（在线）。
    Hit(PlatRoomItem),
    /// 列表完整且没有该房间 → 已离线，可立即判定，无需慢速 detail。
    Absent,
    /// 列表不可用/不完整 → 判未知（保留上次状态，不回落 detail）。
    Unknown,
}

/// 从缓存列表里查房间状态。
async fn plat_room_cached(ctx: &AdapterCtx, plat: i64, rid: &str) -> CachedRoom {
    let Ok(want) = rid.trim().parse::<i64>() else {
        return CachedRoom::Unknown;
    };
    let key = plat.to_string();
    let Ok((items, complete)) = plat_cache()
        .get_or_load(&key, || fetch_plat_rooms(ctx, plat))
        .await
    else {
        // 失败不写缓存：下一轮探测会重试，期间该房间判 Unknown（不回落 detail）。
        tracing::debug!(plat, "子平台房间列表获取失败，判未知等待下一轮");
        return CachedRoom::Unknown;
    };
    // `get_or_load` 回源失败时会退回 `max_stale`（30min）内的旧快照，调用方
    // 无从分辨。旧快照不含新上播的房间——拿它判 `Absent` 会把刚开播的房间
    // 误报成离线。所以 Absent 只认新鲜快照；stale 时降级 Unknown（判未知
    // 保留上次状态）。
    let fresh = plat_cache().fresh(&key).await.is_some();
    match items.iter().find(|it| it.room_id == want || it.id == want) {
        Some(it) => CachedRoom::Hit(it.clone()),
        None if complete && fresh => CachedRoom::Absent,
        None => CachedRoom::Unknown,
    }
}

/// 半糖 449「主播是否在线」的纯判定：看主播名在不在当前房间列表里。
///
/// - 命中 → `Some(true)`（在线）；
/// - 列表完整且未命中 → `Some(false)`（离线）；
/// - 列表不完整且未命中 → `None`（不能断言，调用方回退）。
///
/// 名字按 `trim` 后**精确**匹配（多彩与半糖按主播名关联，见封面复用同源）。
fn bantang_name_verdict(items: &[PlatRoomItem], complete: bool, want: &str) -> Option<bool> {
    let want = want.trim();
    if want.is_empty() {
        return None;
    }
    let hit = items
        .iter()
        .any(|it| it.name.trim() == want || it.title.trim() == want);
    if hit {
        Some(true)
    } else if complete {
        Some(false)
    } else {
        None
    }
}

/// 子平台级代理开关：显式配置优先，缺省继承平台 `use_proxy`。
///
/// Hot51(473) 缺省为「走代理」：它的 RTMP 源站按出口地区/IP 做 ACL，
/// 直连在生产环境拿不到流；其余子平台缺省跟随平台开关。
fn sub_proxy_leg(ctx: &AdapterCtx, plat: i64) -> ProxyLeg {
    let cfg = ctx.cfg.platforms_cfg.get("baoyu");
    // 唯一真相是 config.yml 的 sub_proxies（前端「子平台代理」弹窗写入）：
    // 显式配置优先；未配置一律跟随平台 use_proxy。这里**不内置**「473 必走代理」
    // 的硬编缺省——RTMP 源站地区 ACL 这条知识属于部署配置（你的环境里 473
    // 已显式配置走代理），不属于代码；代码里藏第二真相会在排障时与配置打架。
    let on = cfg
        .and_then(|p| p.sub_proxies.get(&plat.to_string()))
        .copied()
        .unwrap_or_else(|| cfg.map(|p| p.use_proxy).unwrap_or(false));
    if on {
        ProxyLeg::Cdn
    } else {
        ProxyLeg::Direct
    }
}

#[async_trait]
impl SourceAdapter for Baoyu {
    fn name(&self) -> &'static str {
        "baoyu"
    }
    fn matches(&self, url: &str) -> bool {
        url.trim().starts_with("baoyu://")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let (plat, rid) = parse_baoyu_url(room.url)?;
        // 探测**只读子平台房间列表**（一次请求覆盖整平台，30s 缓存）：列表项自带
        // 在线状态与房型 `type`，足够判在播与游客房型门禁。绝不再逐房间打
        // `room/detail`：游客额度按次扣，且门票/付费房 detail 对游客直接 1003，
        // 会把「房型不可录」误判成「观看次数不足」去反复换游客号。
        let non_member = !baoyu_is_vip(ctx).await;
        match plat_room_cached(ctx, plat, &rid).await {
            CachedRoom::Hit(it) => Ok(baoyu_probe_from_list(plat, &rid, &it, non_member)),
            // 列表完整但不含该房间 = 已离线/下架。
            CachedRoom::Absent => Ok(Probe {
                status: LiveStatus::Offline,
                raw_status: None,
                flags: crate::types::ProbeFlags::NONE,
                title: String::new(),
                streamer: String::new(),
                cover: None,
                // 房间不在列表里：类型无从得知，0（免费/不标）。
                opaque: Some(ProbeData(serde_json::json!({
                    "plat": plat, "rid": rid,
                    crate::types::OPAQUE_PLAT_ROOM_TYPE: 0,
                }))),
            }),
            // 列表获取失败/不完整：判未知保留上次状态，不回落 detail。
            CachedRoom::Unknown => Ok(baoyu_probe_unknown(plat, &rid)),
        }
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        // 不在入口按 `probe.live` 直接拒绝：手动开录要求「平台说离线也真的试一次」，
        // 由 Agora 的「无发布者/首帧超时」给出真实结论。下面各分支在拿不到可用
        // 流时，若探测本身就是离线，则统一按 `Offline` 返回（而不是上游错误）。
        let was_live = probe.live();
        let d = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("probe 缺少 opaque".into()))?;
        let plat = d.0.get("plat").and_then(|v| v.as_i64()).unwrap_or(0);
        let rid =
            d.0.get("rid")
                .and_then(|v| v.as_str())
                .ok_or_else(|| SourceError::Upstream("probe 缺少 rid".into()))?
                .to_string();

        // 非会员（账号未开通会员或游客）只能录普通房（type=0），会员不限房型。
        // 非普通房按「当前不可录」收尾（`Offline`，不解除武装、不写错误），与
        // strip 私密/票务一致：监控保持开启显示「等待开播」，房型恢复普通后下一轮
        // 探测变 `Public` 自动继续录制。
        // 先用列表带下来的房型拦截，**不要先调 room_detail**：门票/计时等非普通房
        // 对非会员 detail 必返 1003，先打 detail 会白白触发一次「换游客号」
        // （额度根本没被普通房消耗）。
        let probe_type =
            d.0.get(crate::types::OPAQUE_PLAT_ROOM_TYPE)
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
        let non_member = !baoyu_is_vip(ctx).await;
        if non_member && probe_type > 0 {
            return Err(SourceError::Offline);
        }
        let data = room_detail(ctx, plat, &rid).await?;
        let rd = RoomDetail::from_value(&data);
        let room_type = rd.room_type.max(probe_type);
        if non_member && room_type > 0 {
            return Err(SourceError::Offline);
        }
        let rcode = data.get("code").and_then(|c| c.as_i64());
        // room_detail 返回的是 data 段，这里重新拉整响应判断 code 不便；实际 code 已在 room_detail 校验。
        let _ = rcode;

        let ext = rd.encrypt_ext.as_ref();

        // 474 密语 / 475 Swag：encrypt_ext 直给 Agora token（006/007 前缀内嵌 appid）
        if plat == PLAT_MIYU || plat == PLAT_SWAG {
            let Some(e) = ext else {
                return Err(if was_live {
                    SourceError::Upstream(format!(
                        "baoyu {plat} encrypt_ext 缺失（可能未开播/VIP）"
                    ))
                } else {
                    SourceError::Offline
                });
            };
            let token = str_of(e.get("token"));
            let mut channel = str_of(e.get("channelId"));
            if channel.is_empty() {
                channel = rd.room_id();
            }
            let uid_s = str_of(e.get("uid"));
            if token.is_empty() || channel.is_empty() {
                return Err(if was_live {
                    SourceError::Upstream(format!("baoyu {plat} encrypt_ext 缺 token/channelId"))
                } else {
                    SourceError::Offline
                });
            }
            let mut appid = String::new();
            if (token.starts_with("006") || token.starts_with("007")) && token.len() >= 35 {
                appid = token[3..35].to_string();
            }
            if appid.is_empty() {
                appid = str_of(e.get("appId"));
            }
            let uid_num = uid_s.trim().parse::<u64>();
            // Swag(475) 的 uid 是 UUID：按 Go 的做法走字符串身份（uid 字段传 0，
            // 原文进 buffer.detail["6"]），否则 AP 只返回没有 cert/edges 的占位 buffer。
            let string_uid = plat == PLAT_MIYU || (!uid_s.trim().is_empty() && uid_num.is_err());
            return Ok(StreamPlan::WebRtc(WebRtcPlan {
                app_id: appid,
                channel,
                token,
                uid: uid_num.unwrap_or(0),
                uid_str: uid_s,
                string_uid,
                proxy: ProxyLeg::Api,
            }));
        }

        // 449 半糖：Agora（real_room_id=channel；token 由 kiwi 游客身份现场签发）
        //
        // 与多彩共用同一份实现 `duocai_agora::sign_web_rtc_plan`（签发 + string_uid
        // 派生 + ProxyLeg::Direct 全在那边，2026-12-15 统一）。
        if plat == PLAT_BANTANG {
            let channel = rd.room_id();
            if channel.is_empty() {
                return Err(if was_live {
                    SourceError::Upstream(
                        "baoyu 半糖房间无 real_room_id（可能未开播/付费房）".into(),
                    )
                } else {
                    SourceError::Offline
                });
            }
            let plan = crate::adapters::duocai_agora::sign_web_rtc_plan(&channel).await?;
            return Ok(StreamPlan::WebRtc(plan));
        }

        // 383 小妲己：优先 getPrivateLimit FLV 直链
        if plat == PLAT_XIAODAJI {
            let (req_url, tok) = ext
                .map(|e| (str_of(e.get("reqUrl")), str_of(e.get("token"))))
                .unwrap_or_default();
            if !req_url.is_empty() && !tok.is_empty() {
                let flv = private_limit_flv(ctx, &req_url, &tok).await;
                if !flv.is_empty() {
                    return Ok(StreamPlan::Flv(crate::types::FlvPlan {
                        url: flv,
                        headers: vec![("user-agent".into(), BAOYU_UA_STREAM.into())],
                        proxy: sub_proxy_leg(ctx, plat),
                    }));
                }
            }
            // 回退通用 play_url
        }

        // 通用：play_url 后缀分派
        if rd.play_url.is_empty() {
            return Err(if was_live {
                SourceError::Upstream(format!("baoyu {plat} 房间无可用流（可能未开播）"))
            } else {
                SourceError::Offline
            });
        }
        let low = rd.play_url.split('?').next().unwrap_or("").to_lowercase();
        if low.ends_with(".flv") {
            return Ok(StreamPlan::Flv(crate::types::FlvPlan {
                url: rd.play_url.clone(),
                headers: vec![("user-agent".into(), BAOYU_UA_STREAM.into())],
                proxy: sub_proxy_leg(ctx, plat),
            }));
        }
        if low.ends_with(".m3u8") {
            // 440 番茄等：HLS AES-128 自定义密文 key，还原器随 plan 下发
            return Ok(StreamPlan::Hls(HlsPlan {
                single_connection: false,
                url: rd.play_url.clone(),
                alternates: Vec::new(),
                headers: vec![("user-agent".into(), BAOYU_UA_STREAM.into())],
                proxy: sub_proxy_leg(ctx, plat),
                // 鲍鱼把 16B 明文包在 33B 自定义密文里（desc_data 位移 + base64），
                // 还原函数留在本适配器，下游 capture 不认识「鲍鱼」这个名字。
                keys: HlsKeys::decoder(crate::adapters::baoyu_crypto::decrypt_key_payload),
                variant: VariantPolicy::HighestBitrate,
            }));
        }
        // 473 Hot51：play_url 是 RTMP（`rtmp://pp1.cdnsi.com/live/...`）。
        // CDN 有地区白名单 + 按出口 IP 的 ACL，必须走 Cdn 代理腿；ffmpeg 侧还要
        // 用原始域名做 tcUrl（见 `rtmp_driver`），否则握手阶段就被 CDN 断掉。
        if low.starts_with("rtmp://") || low.starts_with("rtmps://") {
            return Ok(StreamPlan::Rtmp(crate::types::RtmpPlan {
                url: rd.play_url.clone(),
                headers: vec![("user-agent".into(), BAOYU_UA_STREAM.into())],
                proxy: sub_proxy_leg(ctx, plat),
            }));
        }
        Err(SourceError::Unsupported(format!(
            "baoyu 子平台 {plat} 取流方式暂不支持（play_url 尾部不识）"
        )))
    }
}

fn urlencode(s: &str) -> String {
    vigilrec_net::percent_encode(s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// sub_proxy_leg：显式 sub_proxies 优先，未配置跟随平台 use_proxy。
    /// 不内置任何「某子平台必走代理」的硬编缺省（唯一真相在 config.yml）。
    #[test]
    fn sub_proxy_leg_hot51_defaults_to_proxy_and_explicit_wins() {
        // 无任何配置：任意子平台跟随平台 use_proxy=false → Direct。
        let bare = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "baoyu",
        );
        assert_eq!(sub_proxy_leg(&bare, PLAT_HOT51), ProxyLeg::Direct);
        assert_eq!(sub_proxy_leg(&bare, PLAT_BANTANG), ProxyLeg::Direct);
        // 平台 use_proxy=true 时未配置的子平台 → Cdn。
        let mut cfg_on = vigilrec_config::Config::default();
        cfg_on.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                use_proxy: true,
                ..Default::default()
            },
        );
        let inherited = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(cfg_on),
            "baoyu",
        );
        assert_eq!(sub_proxy_leg(&inherited, PLAT_HOT51), ProxyLeg::Cdn);
        // 显式 sub_proxies["473"]=false 覆盖平台开关 → Direct。
        let mut cfg = vigilrec_config::Config::default();
        cfg.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                use_proxy: true,
                sub_proxies: BTreeMap::from([("473".to_string(), false)]),
                ..Default::default()
            },
        );
        let explicit_off = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(cfg),
            "baoyu",
        );
        assert_eq!(
            sub_proxy_leg(&explicit_off, PLAT_HOT51),
            ProxyLeg::Direct,
            "显式配置必须覆盖平台开关"
        );
    }

    #[test]
    fn parse_url() {
        assert_eq!(
            parse_baoyu_url("baoyu://474/12345").unwrap(),
            (474, "12345".into())
        );
        assert!(parse_baoyu_url("baoyu://bad").is_err());
        assert!(parse_baoyu_url("baoyu://383/").is_err());
    }

    #[test]
    fn plat_room_item_parses_string_and_number_fields() {
        // 真实响应里 id/room_id/online/view_count 字符串与数字混用。
        let m = serde_json::json!({
            "id": "4306222",
            "room_id": "4306223",
            "name": "主播A",
            "title": "标题A",
            "cover": "https://cdn/a.jpg",
            "online": "1",
            "view_count": "1234",
            "type": "2"
        });
        let it = PlatRoomItem::from_value(&m).unwrap();
        assert_eq!((it.id, it.room_id), (4306222, 4306223));
        assert_eq!((it.name.as_str(), it.title.as_str()), ("主播A", "标题A"));
        assert!(it.online);
        assert_eq!(it.viewers, 1234);
        assert_eq!(it.room_type, 2, "列表项自带房型 type");

        let m2 = serde_json::json!({"id": 7, "room_id": 0, "online": 0});
        let it2 = PlatRoomItem::from_value(&m2).unwrap();
        assert_eq!(it2.room_id, 7, "room_id 缺失时回落 id");
        assert!(!it2.online);

        assert!(PlatRoomItem::from_value(&serde_json::json!({})).is_none());
    }

    #[test]
    fn bantang_name_verdict_three_states() {
        let mk = |n: &str| PlatRoomItem {
            id: 1,
            room_id: 1,
            name: n.to_string(),
            title: String::new(),
            cover: String::new(),
            online: true,
            viewers: 0,
            room_type: 0,
        };
        let items = vec![mk("疯狂女团"), mk("阿冷不太冷o")];

        // 命中 → 在线。
        assert_eq!(bantang_name_verdict(&items, true, "疯狂女团"), Some(true));
        // 不命中 + 列表完整 → 离线。
        assert_eq!(
            bantang_name_verdict(&items, true, "差不多姑娘"),
            Some(false)
        );
        // 不命中 + 列表不完整 → 不能断言。
        assert_eq!(bantang_name_verdict(&items, false, "差不多姑娘"), None);
        // 空名 → 不判。
        assert_eq!(bantang_name_verdict(&items, true, "  "), None);
        // 首尾空白 trim 后匹配。
        assert_eq!(bantang_name_verdict(&items, true, " 疯狂女团 "), Some(true));
    }

    #[test]
    fn norm_token_prefix() {
        assert_eq!(norm_token("abc"), "bearer abc");
        assert_eq!(norm_token("bearer abc"), "bearer abc");
        assert_eq!(norm_token("Bearer abc"), "Bearer abc");
        assert_eq!(norm_token("  "), "");
    }

    #[test]
    fn matches_baoyu_scheme() {
        let b = Baoyu;
        assert!(b.matches("baoyu://474/x"));
        assert!(!b.matches("https://x"));
    }

    #[test]
    fn str_of_variants() {
        assert_eq!(str_of(Some(&serde_json::json!("abc"))), "abc");
        assert_eq!(str_of(Some(&serde_json::json!(123))), "123");
        assert_eq!(str_of(Some(&serde_json::json!(true))), "1");
        assert_eq!(str_of(None), "");
    }

    #[test]
    fn account_profile_from_data_parses_profile_fields() {
        let v = serde_json::json!({
            "vip_time": "2026-01-01 00:00:00",
            "vip_days": 30,
            "is_vip": 1,
            "view_times": "3",
        });
        let p = account_profile_from_data(&v);
        assert_eq!(p.expire_at, "2026-01-01 00:00:00");
        assert_eq!(p.vip_days, 30);
        assert!(p.is_vip);
        assert_eq!(p.view_times, 3);
        // 游客/非会员：vip_time=null、vip_days=0，但 view_times 仍有值。
        let guest = account_profile_from_data(&serde_json::json!({
            "vip_time": null,
            "vip_days": 0,
            "is_vip": 0,
            "view_times": 3,
        }));
        assert!(guest.expire_at.is_empty());
        assert_eq!(guest.vip_days, 0);
        assert!(!guest.is_vip);
        assert_eq!(guest.view_times, 3);
    }

    /// 会员与游客必须落**不同槽位**：两者是不同身份（`member` 标志 / 额度 /
    /// 可切回），混用一个槽位会让游客 token 把会员 token 顶掉。
    #[test]
    fn account_slot_separates_member_and_guest() {
        let mut cfg = vigilrec_config::Config::default();
        let pc = vigilrec_config::PlatformConfig {
            username: "alice".into(),
            password: "pw".into(),
            ..Default::default()
        };
        cfg.platforms_cfg.insert("baoyu".into(), pc);

        let member = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(cfg),
            "baoyu",
        );
        let guest = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "baoyu",
        );
        assert_eq!(account_key(&member), "baoyu-alice");
        assert_eq!(account_key(&guest), "baoyu-guest");
        assert_ne!(account_key(&member), account_key(&guest));
        // 显式选择游客后，即便配了账号也走游客槽（身份与界面一起切换）。
        assert_eq!(account_key_with(&member, true), "baoyu-guest");
        assert_eq!(account_key_with(&guest, false), "baoyu-guest");
    }

    /// 寿命优先服务端 `expires_in`（秒，实测 51840000 = 600 天），
    /// 字段缺失/非法才回落兜底值。
    #[test]
    fn token_expiry_uses_server_expires_in_then_falls_back() {
        let now = now_ms();
        let server = serde_json::json!(51_840_000);
        let exp = token_expires_at_ms(Some(&server), GUEST_TOKEN_FALLBACK_MS);
        assert!(exp >= now + 51_840_000_000 - 1_000);
        assert!(exp <= now + 51_840_000_000 + 1_000);
        // 字符串形态同样认（jsonx 兼容数字/字符串）。
        let server_str = serde_json::json!("51840000");
        assert!(
            token_expires_at_ms(Some(&server_str), GUEST_TOKEN_FALLBACK_MS)
                >= now + 51_840_000_000 - 1_000
        );
        // 缺失 / 0 / 负数 / 非数字 → 兜底。
        for bad in [
            None,
            Some(serde_json::json!(0)),
            Some(serde_json::json!(-5)),
            Some(serde_json::json!("x")),
        ] {
            let exp = token_expires_at_ms(bad.as_ref(), GUEST_TOKEN_FALLBACK_MS);
            assert!(exp >= now + GUEST_TOKEN_FALLBACK_MS - 1_000);
            assert!(exp <= now + GUEST_TOKEN_FALLBACK_MS + 1_000);
        }
        // 会员兜底 6h 同理。
        let exp = token_expires_at_ms(None, MEMBER_TOKEN_FALLBACK_MS);
        assert!(exp >= now + MEMBER_TOKEN_FALLBACK_MS - 1_000);
    }

    #[test]
    fn room_detail_parse() {
        let v = serde_json::json!({
            "play_url": "http://x/a.m3u8",
            "real_room_id": "888",
            "encrypt_ext": {"playType": "agora", "token": "006abc", "channelId": "ch1"},
            "name": "主播A",
            "title": "标题"
        });
        let d = RoomDetail::from_value(&v);
        assert_eq!(d.play_url, "http://x/a.m3u8");
        assert_eq!(d.room_id(), "888");
        assert!(d.encrypt_ext.is_some());
    }

    /// 383 getPrivateLimit 不能手工覆盖 User-Agent：UA 必须由指纹栈按模拟档给，
    /// 手工塞 `okhttp/4.8.0` 会命中 Cloudflare WAF（403 拦截页）。
    #[test]
    fn private_limit_headers_do_not_override_user_agent() {
        let hs = private_limit_headers("tok123");
        assert!(
            hs.iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("user-agent")),
            "private_limit_headers 不得设置 User-Agent"
        );
        assert!(hs
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer tok123"));
    }

    /// 自动换号只在游客模式启用：配了会员账号(未显式选游客) → 不是游客；
    /// 没配账号 / 显式选了游客 → 是游客（1003 时该自动换新 device_id 号）。
    #[test]
    fn guest_mode_gate_for_auto_switch() {
        let mut cfg = vigilrec_config::Config::default();
        cfg.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                username: "alice".into(),
                password: "pw".into(),
                ..Default::default()
            },
        );
        let member = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(cfg.clone()),
            "baoyu",
        );
        let guest = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(vigilrec_config::Config::default()),
            "baoyu",
        );
        assert!(baoyu_is_guest_mode(&guest));
        // 配了账号且未显式选游客时为会员模式（不被自动换号）。
        assert!(!baoyu_is_guest_mode(&member));
        assert_eq!(member_key(&member).as_deref(), Some("baoyu-alice"));

        // 显式选择游客持久化在 config.yml 的 extra.active_identity：
        // 即使配了会员账号，也走游客槽且启用自动换号。
        let mut guest_cfg = cfg;
        guest_cfg
            .platforms_cfg
            .get_mut("baoyu")
            .unwrap()
            .extra
            .insert(
                vigilrec_config::PlatformConfig::ACTIVE_IDENTITY_KEY.into(),
                "guest".into(),
            );
        let explicit_guest = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(guest_cfg),
            "baoyu",
        );
        assert!(baoyu_is_guest_mode(&explicit_guest));
        assert_eq!(account_key(&explicit_guest), GUEST_SLOT);
    }

    /// gen_device_id 每次都是新的 32 位小写 hex（换号即换设备身份）。
    #[test]
    fn gen_device_id_fresh_each_call() {
        let a = bc::gen_device_id();
        let b = bc::gen_device_id();
        assert_eq!(a.len(), 32);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a, b);
    }

    // ===== 1003 换号频率闸（try_claim_reswitch 纯函数）=====

    #[test]
    fn reswitch_gate_allows_once_per_window() {
        let win = RESWITCH_WINDOW_MS;
        // 从未换过（last=0，now 远大于窗口）→ 允许。
        assert!(try_claim_reswitch(1_000_000, 0, win));
        // 窗口内（now - last < win）→ 拒绝。
        assert!(!try_claim_reswitch(1_000_000, 1_000_000, win));
        assert!(!try_claim_reswitch(1_000_000 + win - 1, 1_000_000, win));
        // 刚好等于窗口 → 允许。
        assert!(try_claim_reswitch(1_000_000 + win, 1_000_000, win));
        // 超窗 → 允许。
        assert!(try_claim_reswitch(1_000_000 + win + 1, 1_000_000, win));
    }

    #[test]
    fn baoyu_room_status_gates_guest_non_public_rooms() {
        assert_eq!(baoyu_room_status(true, 0, true), LiveStatus::Public);
        assert_eq!(baoyu_room_status(true, 1, true), LiveStatus::Ticket);
        assert_eq!(baoyu_room_status(true, 2, true), LiveStatus::PerMinute);
        assert_eq!(baoyu_room_status(true, 3, true), LiveStatus::Private);
        assert_ne!(baoyu_room_status(true, 4, true), LiveStatus::Public);
        // 会员不限房型。
        for t in 0..=4 {
            assert_eq!(baoyu_room_status(true, t, false), LiveStatus::Public);
        }
        assert_eq!(baoyu_room_status(false, 1, false), LiveStatus::Offline);
    }

    #[test]
    fn probe_from_list_uses_room_type_without_detail() {
        let item = |room_type: i64, online: bool| PlatRoomItem {
            id: 4876,
            room_id: 4876,
            name: "主播".into(),
            title: "标题".into(),
            cover: "https://cdn/a.jpg".into(),
            online,
            viewers: 100,
            room_type,
        };
        // 游客正常房：列表命中即在线可录。
        let p = baoyu_probe_from_list(449, "4876", &item(0, true), true);
        assert_eq!(p.resolved(), LiveStatus::Public);
        assert!(p.live());
        assert_eq!(p.streamer, "主播");
        assert_eq!(p.title, "标题");
        // 游客门票/计时/密码房：只给 GATED 状态，不进入自动开录。
        assert_eq!(
            baoyu_probe_from_list(449, "4876", &item(1, true), true).resolved(),
            LiveStatus::Ticket
        );
        assert_eq!(
            baoyu_probe_from_list(449, "4876", &item(2, true), true).resolved(),
            LiveStatus::PerMinute
        );
        // 会员不限房型。
        assert_eq!(
            baoyu_probe_from_list(449, "4876", &item(1, true), false).resolved(),
            LiveStatus::Public
        );
        // 列表里 online=0 → 离线，但仍保留房型供徽标展示。
        let off = baoyu_probe_from_list(449, "4876", &item(1, false), false);
        assert_eq!(off.resolved(), LiveStatus::Offline);
        assert_eq!(off.plat_room_type(), Some(1));
        // 列表缺失（Unknown）不猜离线、不回落 detail。
        let unk = baoyu_probe_unknown(449, "4876");
        assert_eq!(unk.resolved(), LiveStatus::Unknown);
        assert_eq!(unk.plat_room_type(), Some(0));
    }

    #[test]
    fn room_reswitch_gate_blocks_same_room_frequency_only() {
        let now = 1_000_000;
        let global_win = 10_000;
        let room_cd = 60_000;
        assert!(try_claim_room_reswitch(now, 0, 0, global_win, room_cd));
        // 全局登录频率闸仍然生效。
        assert!(!try_claim_room_reswitch(
            now,
            now - 5_000,
            0,
            global_win,
            room_cd
        ));
        // 同一房间 60s 内二次 1003 不再换号。
        assert!(!try_claim_room_reswitch(
            now,
            now - 20_000,
            now - 30_000,
            global_win,
            room_cd
        ));
        // 冷却过后可再换。
        assert!(try_claim_room_reswitch(
            now,
            now - 20_000,
            now - room_cd,
            global_win,
            room_cd
        ));
    }

    /// detail 缓存：过期项在 get 时被删除、put 时全量修剪，不会无界增长。
    #[test]
    fn detail_cache_evicts_expired_entries() {
        // 清空进程级缓存，避免与其它用例串扰。
        *DETAIL.lock().unwrap_or_else(|e| e.into_inner()) = None;
        detail_cache_put("t/a", serde_json::json!({"a": 1}));
        // 推进 5s（> 4s TTL）：get 应删掉过期项并返回 None。
        {
            let mut g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.as_mut().unwrap();
            for (_, exp) in c.map.values_mut() {
                *exp -= 5_000;
            }
        }
        assert!(detail_cache_get("t/a").is_none());
        let len_after_get = {
            let g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
            g.as_ref().map(|c| c.map.len()).unwrap_or(0)
        };
        assert_eq!(len_after_get, 0, "过期项必须在 get 时被删除");
        // put 修剪：塞一个「早被跳读、没人再 get」的陈旧 key，put 新 key 时应被清走。
        {
            let mut g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
            let c = g.get_or_insert_with(|| DetailCache {
                map: BTreeMap::new(),
            });
            c.map.insert(
                "t/ghost".into(),
                (serde_json::json!({"ghost": true}), now_ms() - 9_000),
            );
        }
        detail_cache_put("t/new", serde_json::json!({"n": 2}));
        let keys: Vec<String> = {
            let g = DETAIL.lock().unwrap_or_else(|e| e.into_inner());
            c_keys(g.as_ref().unwrap())
        };
        assert_eq!(keys, vec!["t/new".to_string()], "put 必须修剪过期项");
        *DETAIL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    // ===== token_state 的 member 判据（extra.member 防御性校验）=====

    fn member_record(member_flag: bool) -> vigilrec_net::TokenRecord {
        vigilrec_net::TokenRecord::new("bearer x".to_string(), now_ms() + 60_000)
            .with_extra(serde_json::json!({ "member": member_flag }))
    }

    #[tokio::test]
    async fn token_state_member_requires_extra_member_flag() {
        // 游客 token（extra.member=false）即便误存在会员槽，也不得判为会员。
        let mut cfg = vigilrec_config::Config::default();
        cfg.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                username: "alice".into(),
                ..Default::default()
            },
        );
        let ctx = AdapterCtx::bare(
            vigilrec_net::PlainClient::new(),
            std::sync::Arc::new(cfg),
            "baoyu",
        );
        tokens().store("baoyu-alice", member_record(false)).await;
        let st = Baoyu::token_state(&ctx).await.unwrap();
        assert!(!st.member, "extra.member=false 的槽不是会员");
        // 真 member 标记 → 判为会员。
        tokens().store("baoyu-alice", member_record(true)).await;
        let st = Baoyu::token_state(&ctx).await.unwrap();
        assert!(st.member);
        tokens().invalidate("baoyu-alice").await;
    }

    // ===== 业务错误码分类（对齐 girlscam api_error：1003/1035/1002）=====
    fn resp(code: i64, msg: &str) -> ByResp {
        ByResp {
            code,
            data: None,
            msg: msg.to_string(),
        }
    }

    /// DetailCache 的 key 列表（测试辅助）。
    fn c_keys(c: &DetailCache) -> Vec<String> {
        c.map.keys().cloned().collect()
    }

    /// 1003 换号后仍 1003 → 权限错误（Denied），不再重试该房间。
    /// 这里只验证 「api_error 还是把它归 rate_limited」——Denied 是 `room_detail`
    /// 在换号重试返回仍 1003 时才构造的专用分支（不经过 api_error）。
    #[test]
    fn permission_denied_is_non_retryable_and_kind_denied() {
        let e = SourceError::Denied("鲍鱼盒子观看次数不足（换号后仍 1003）".into());
        assert!(!e.retryable(), "权限错误不得再重试");
        assert_eq!(e.kind(), "denied");
        assert_eq!(e.pause(), None, "Denied 不等退避，直接停");
        assert!(e.to_string().contains("权限错误"));
    }

    #[test]
    fn code_1003_is_rate_limited() {
        let backoff = std::time::Duration::from_secs(60);
        let err = api_error(&resp(1003, "观看次数不足"), backoff);
        match err {
            SourceError::RateLimited {
                message,
                retry_after,
            } => {
                assert!(message.contains("观看次数不足"));
                assert_eq!(retry_after, Some(backoff));
            }
            other => panic!("期望 RateLimited，实际 {other:?}"),
        }
    }

    #[test]
    fn code_1035_is_auth() {
        match api_error(
            &resp(1035, "登录已失效"),
            std::time::Duration::from_secs(60),
        ) {
            SourceError::Auth(m) => assert!(m.contains("登录已失效")),
            other => panic!("期望 Auth，实际 {other:?}"),
        }
    }

    #[test]
    fn code_1002_is_upstream_not_found() {
        match api_error(
            &resp(1002, "房间不存在"),
            std::time::Duration::from_secs(60),
        ) {
            SourceError::Upstream(m) => assert!(m.contains("房间不存在")),
            other => panic!("期望 Upstream，实际 {other:?}"),
        }
    }

    #[test]
    fn msg_containing_not_found_is_upstream() {
        // 非标准码但 msg 含「不存在」→ Upstream（对齐 girlscam 兜底分支）。
        match api_error(
            &resp(500, "直播间不存在"),
            std::time::Duration::from_secs(60),
        ) {
            SourceError::Upstream(m) => assert!(m.contains("不存在")),
            other => panic!("期望 Upstream，实际 {other:?}"),
        }
    }

    #[test]
    fn record_not_found_is_room_gone() {
        assert!(room_gone(&resp(500, "获取数据失败:record not found")));
        assert!(room_gone(&resp(500, "直播间不存在")));
        assert!(room_gone(&resp(1002, "")));
        // 临时取数失败不是「房间没了」，仍按上游异常重试。
        assert!(!room_gone(&resp(500, "获取数据失败:code != 200")));
    }

    #[test]
    fn no_live_data_is_offline_not_upstream() {
        assert!(no_live_data(&resp(500, "获取数据失败:code != 200")));
        assert!(!no_live_data(&resp(500, "record not found")));
    }

    #[test]
    fn ok_code_accepts_200_and_20000() {
        assert!(is_ok_code(200));
        assert!(is_ok_code(20000));
        assert!(!is_ok_code(1003));
        assert!(!is_ok_code(0));
    }
}
