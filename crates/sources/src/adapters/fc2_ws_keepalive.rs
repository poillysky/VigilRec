//! FC2 长连接守护（对齐参考实现 `fc2-live-dl-go` / `fc2-live-dl`）。
//!
//! # 为什么需要它
//!
//! FC2 的 HLS 子清单/分片 token **只在 control WebSocket 会话活跃期间有效**：
//! WS 一关，`master_playlist` 仍宽容返回 200（不校验），但其下发的子清单
//! `/N/playlist?...` 与 `.ts` 分片会被严格校验并直接 403 `Forbidden`。
//!
//! 参考实现（Go/Python）的做法是「整场录制复用同一个 control WS，从不关闭」，
//! 采集层用普通 HTTP 在 WS 存活期间去拉 master→子清单→分片，全程 200。
//!
//! 我们原来的 FC2 适配器是「每次 `fetch_playlist` 现开一个 WS，拿到清单就关」，
//! 采集层随后再去拉子清单时 WS 早已关闭 → 403，视频拉不出来。
//!
//! 本模块提供一个按 `channel_id` 复用的**长连接守护**：录制期间保持一条 control
//! WS 常开并周期性重发 `get_hls_information` 保活，WS 掉线则指数退避重连，
//! 直到调用方显式释放（guard drop）。
//!
//! 只要这条 WS 活着，采集层用**任何**独立连接去拉 master→子清单→分片都会被放行
//! （已实测：WS 常开时独立连接连续 5 轮 master/sub/frag 全 200）。
//!
//! # 用法
//!
//! ```ignore
//! // 录制前获取（幂等）：返回的 guard 存活期间守护常开，全部 drop 后才关闭。
//! let guard = Fc2Keepalive::acquire(&ctx, "18139687").await?;
//! // … record_hls(...).await …（采集层拉流都在 WS 存活期间）
//! drop(guard); // 录制结束，若无其它持有者则关闭 WS
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;

use vigilrec_config::ProfileLeg;
use vigilrec_net::HttpClient;

use super::fc2::{build_control_ws_url, control_form, effective_cookie, orz_from_cookie};
use crate::adapter::AdapterCtx;

/// 保活心跳间隔：每这么久在 WS 上发一次 `{"name":"heartbeat"}`。
/// 对齐参考 `refs/fc2-live-dl-go`：FC2 只认 `heartbeat` 当心跳，**30s 不发就踢**。
/// 取 15s（比 30s 更保守）确保稳定保活。
const KEEPALIVE_INTERVAL_SECS: u64 = 15;

/// `get_hls_information` 刷新间隔：master 清单 token 短命（实测 ~10s 级），
/// 守护缓存的 master 需定期刷新，采集层复用时才有效。取 15s（=心跳节拍）。
const GET_HLS_REFRESH_SECS: u64 = 15;

/// WS 掉线重连的退避上限（秒）。
const RECONNECT_MAX_BACKOFF_SECS: u64 = 60;

/// 全局守护注册表：channel_id → 守护内部状态。`acquire` 幂等复用。
static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<Inner>>>> = OnceLock::new();

/// 平台名是否允许获取 FC2 长连接守护（小写精确匹配，避免裸数字 URL 串台）。
fn fc2_platform(platform: &str) -> bool {
    platform.eq_ignore_ascii_case("fc2")
}

fn registry() -> &'static Mutex<HashMap<String, Arc<Inner>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// FC2 所有房间共用**同一个 Cookie**，FC2 对同 Cookie 的并发 control WS 有上限。
/// 历史做法是用进程级信号量把**同时在场**的守护数压到 2，多余的房排队——但这会
/// 把多房并行录制锁成串行，用户要求多房必须能一起录。现已取消该硬闸门：每个房
/// 都照常建守护拿到活 token，互不等待。若极端数量下仍偶发「陪跑死 token」，由
/// `cached_playlist` 复用守护常开 WS 里的活 token 兜底，而非阻塞别的房开录。
/// FC2 各房「进入录制」之间的**最小错峰间隔**（毫秒）。
///
/// 冷启时若多场在加载阶段挤在一起、几乎同时逼近 `Recording`，可能短时超过
/// 同 Cookie 的并发上限、产生头几秒 403 瞬态。对 fc2 把引擎层的「同平台启动
/// 最小间隔」抬高到本值，让各房像真实观战一样「一个一个」拉开进入录制，逐个
/// 拿到活 token；已进入录制（`Recording`）后互不阻塞，一起录不打架。
pub const FC2_MIN_START_GAP_MS: i64 = 8_000;

/// 守护 task 需要的最小上下文快照（不持有 `&AdapterCtx`）。
struct Kctx {
    http: Arc<dyn HttpClient>,
    cookie: Box<dyn Fn() -> String + Send + Sync>,
    orz: Box<dyn Fn() -> String + Send + Sync>,
    host: String,
}

struct Inner {
    channel_id: String,
    kctx: Kctx,
    /// 停止信号：drop 最后一份 guard 时触发。
    stop: Notify,
    /// 当前存活的 `Fc2Keepalive` guard 数量。用显式计数替代脆弱的
    /// `Arc::strong_count` 判断——run_keeper 在跑 `run_ws_session` 期间持有
    /// 一份 `Arc<Inner>` 强引用，会使 `strong_count` 恒 > 2，导致旧逻辑在
    /// guard 全部 drop 后**永不清理守护**（幽灵守护无限重连刷屏的根因）。
    guards: std::sync::atomic::AtomicUsize,
    /// 守护 WS 最近一次 `get_hls_information` 拿到的 master 清单地址
    /// （`(存续时刻ms, url, quality)`）。采集层直接复用它，避免另开一条
    /// control WS 拿到「陪跑死 token」——WS 活着时这个 token 才有效。
    playlist: Mutex<Option<(i64, String, i64)>>,
}

/// 守护缓存里 master 清单地址的有效期：超过即视为陈旧，采集层回退到
/// 自己拉取（`fetch_playlist_once`）。守护每 15s 刷新一次，取 25s 兜底。
const KEEPER_PLAYLIST_TTL_MS: i64 = 25_000;

/// `PlaylistOutcome` 在这里为避免循环依赖用一个轻量副本表达。
pub(crate) enum KeeperPlaylist {
    Ready { url: String, quality: i64 },
}

/// 供采集层（`fc2::fetch_playlist`）调用：若该频道有存活的守护且缓存了新鲜的
/// master 清单地址，直接返回它（这条 WS 活着 → 采集层拉子清单/分片不会被 403）。
/// 返回 `None` 表示无守护或缓存陈旧，调用方回退到常规拉取。
pub(crate) fn cached_playlist(channel_id: &str) -> Option<KeeperPlaylist> {
    let reg = registry().lock().ok()?;
    let inner = reg.get(channel_id)?;
    let guard = inner.playlist.lock().ok()?;
    let (at, url, quality) = guard.as_ref()?;
    if vigilrec_net::now_ms().saturating_sub(*at) < KEEPER_PLAYLIST_TTL_MS {
        Some(KeeperPlaylist::Ready {
            url: url.clone(),
            quality: *quality,
        })
    } else {
        None
    }
}

/// 该频道是否有存活的守护（注册表里有条目）。此刻起采集层**不应**再自开
/// control WS，否则会与守护竞争把彼此的 token 弄死。
pub(crate) fn keeper_active(channel_id: &str) -> bool {
    registry()
        .lock()
        .map(|reg| reg.contains_key(channel_id))
        .unwrap_or(false)
}

/// 在录制进行时，采集层等待守护给出新鲜 master 清单地址（守护的 WS 独占
/// getControlServer，避免并发把 token 弄死）。守护若尚未就绪则轮询等待，超时返回 None。
pub(crate) async fn wait_playlist(channel_id: &str, timeout: Duration) -> Option<KeeperPlaylist> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(p) = cached_playlist(channel_id) {
            return Some(p);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 对外句柄：`Drop` 时若自己是注册表最后一份持有者，则从注册表移除并唤醒守护退出。
pub struct Fc2Keepalive {
    channel_id: String,
    inner: Arc<Inner>,
}

impl Drop for Fc2Keepalive {
    fn drop(&mut self) {
        // 用显式 guard 计数判断是否最后一份，而不是 `Arc::strong_count`：
        // run_keeper 在跑 `run_ws_session` 时持有一份 `Arc<Inner>`，strong_count
        // 恒 > 2，旧逻辑因此永远不清理守护（幽灵守护无限重连）。
        use std::sync::atomic::Ordering;
        let last = {
            let Ok(reg) = registry().lock() else {
                return;
            };
            // 只对注册表里仍是自己这条的情况计数（可能已被 Terminal/下线路径移除）。
            match reg.get(&self.channel_id) {
                Some(cur) if Arc::ptr_eq(cur, &self.inner) => {
                    let prev = self.inner.guards.fetch_sub(1, Ordering::AcqRel);
                    prev <= 1
                }
                // 注册表已无本条目：说明守护已被其它路径清理，无需再处理。
                _ => false,
            }
        };
        if last {
            let Ok(mut reg) = registry().lock() else {
                return;
            };
            if let Some(cur) = reg.get(&self.channel_id) {
                if Arc::ptr_eq(cur, &self.inner) {
                    reg.remove(&self.channel_id);
                    self.inner.stop.notify_waiters();
                }
            }
        }
    }
}

impl Fc2Keepalive {
    /// 若 `url` 是 FC2 频道地址则获取守护，否则返回 `None`。
    /// 供录制层在拉起 HLS 前无条件调用：非 fc2 平台零成本跳过。
    pub async fn acquire_for_url(ctx: &AdapterCtx, url: &str) -> Option<Fc2Keepalive> {
        // 只认平台为 fc2 的房间：FC2 `channel_id` 也接受裸数字，其它平台
        // （如 douyin 的裸房间号）会被误判成 FC2 频道，从而拉起幽灵守护
        // 持续请求 getControlServer 并刷屏重连告警。
        if !fc2_platform(&ctx.platform) {
            return None;
        }
        let channel_id = super::fc2::channel_id(url)?;
        match Self::acquire(ctx, &channel_id).await {
            Ok(guard) => Some(guard),
            Err(e) => {
                tracing::warn!(channel = %channel_id, error = %e, "fc2 长连接守护启动失败，降级为不守护");
                None
            }
        }
    }

    /// 幂等获取（或创建）该 channel 的长连接守护。返回的 guard 必须存活到录制结束。
    ///
    /// 新建守护前先等全局并发闸门（[`FC2_MAX_CONCURRENT_KEEPERS`]）放行——FC2 同
    /// Cookie 并发 control WS 超限会拿「陪跑死 token」，所以这里把同时在场的 FC2
    /// 守护数压到上限内，多余的房排队等待。**等闸门时不能持注册表锁**（否则会与
    /// 正在释放的守护互锁），故先查是否已有可复用的守护，没有再释放锁去等 permit。
    pub async fn acquire(ctx: &AdapterCtx, channel_id: &str) -> Result<Fc2Keepalive, String> {
        // 第一段：持锁快速路径——已存在守护则直接复用（复用不占新闸门名额）。
        if let Some(existing) = {
            let reg = registry()
                .lock()
                .map_err(|e| format!("fc2 守护注册表锁中毒：{e}"))?;
            reg.get(channel_id).cloned()
        } {
            existing
                .guards
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            return Ok(Fc2Keepalive {
                channel_id: channel_id.to_string(),
                inner: existing,
            });
        }

        // 无守护 → 直接建守护，**不排队、不阻塞**。多房并行录制必须全部立即开录，
        // 不能被并发闸门卡住；死 token 由守护常开 WS 复用「活 token」解决
        // （见 `cached_playlist`），无需限制同时在场守护数。持锁再确认一次
        // （期间可能已有别人建好）避免重复建。
        //
        // 命名守护租约：同一 Cookie 下多个守护并行会互相拉扯服务端「活 token」，
        // 故守护分「主/陪」两级——先起的拿主（primary）做权威刷新，后起的为陪
        // （secondary）沿用主刷新出的活 token、尽量不再单独刷新抢 token。该租约
        // 在服务端侧不改变建 WS 的时机（守护照建，保证采集层始终有活 token 兜底）。
        let mut reg = registry()
            .lock()
            .map_err(|e| format!("fc2 守护注册表锁中毒：{e}"))?;
        if let Some(existing) = reg.get(channel_id).cloned() {
            existing
                .guards
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            drop(reg);
            return Ok(Fc2Keepalive {
                channel_id: channel_id.to_string(),
                inner: Arc::clone(&existing),
            });
        }
        let kctx = Kctx {
            http: ctx.http_for(ProfileLeg::Api),
            cookie: {
                let c = ctx.clone();
                Box::new(move || effective_cookie(&c))
            },
            orz: {
                let c = ctx.clone();
                Box::new(move || orz_from_cookie(&c))
            },
            host: super::fc2::host_for(ctx),
        };
        let inner = Arc::new(Inner {
            channel_id: channel_id.to_string(),
            kctx,
            stop: Notify::new(),
            guards: std::sync::atomic::AtomicUsize::new(1),
            playlist: Mutex::new(None),
        });
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        vigilrec_task::TaskSet::process_global().spawn("fc2-ws-keepalive", run_keeper(weak));
        reg.insert(channel_id.to_string(), Arc::clone(&inner));
        Ok(Fc2Keepalive {
            channel_id: channel_id.to_string(),
            inner,
        })
    }
}

/// 守护主循环：连 WS → 保活，掉线退避重连，直到注册表移除（本 channel 已无守护）。
async fn run_keeper(weak: Weak<Inner>) {
    // 初始退避就要足够大：FC2 的 control WS 对「频繁 getControlServer」有反滥用
    // 风控，短重连（1~4s）会把整个 cookie 会话打成 4501（连正常拉流一起封）。
    // 所以起步 15s、封顶 60s；只有「稳定存活过一段」的会话才把退避复位。
    const INITIAL_BACKOFF_SECS: u64 = 15;
    const STABLE_SESSION_SECS: u64 = 60;
    // 连续多少次「拿不到 WS 地址」判定该 channel 已彻底失效（下播/删号/无效），
    // 主动注销守护退出，避免幽灵守护对不存在/已下播的频道无限重连刷屏。
    const MAX_EMPTY_ADDR_STREAK: u32 = 5;
    let mut backoff = INITIAL_BACKOFF_SECS;
    let mut empty_addr_streak: u32 = 0;
    loop {
        let Some(inner) = weak.upgrade() else { return };
        // 注册表里已没有本 channel（或已换成别的实例）→ 本守护已被取代/释放，退出。
        if !registry_owns(&inner) {
            return;
        }

        let started = tokio::time::Instant::now();
        match run_ws_session(&inner).await {
            SessionEnd::Stopped => return,
            SessionEnd::Terminal(code) => {
                // 房间级受限（付费/登录/多连接）：重连不会成功。终止守护并从注册表
                // 注销，避免无限重连刷屏；房间恢复可播后由下一次录制重新 acquire。
                tracing::info!(
                    channel = %inner.channel_id,
                    code,
                    "fc2 守护：房间受限（付费/需登录），停止守护不再重连"
                );
                remove_if_self(&inner);
                return;
            }
            SessionEnd::Dropped(e) => {
                // 4512 多连接：说明此刻还有另一条 control WS 占着本房间（多半是上一轮
                // 采集/探测尚未退出的连接）。这不是不可播，退避稍长一点让旧连接先释放，
                // 守护随后重连即可拿回唯一 WS。避免和录制侧反复抢连接互相踢成死 token。
                let multi_conn = e.contains("code=4512");
                if e.contains("未返回 WS 地址") {
                    empty_addr_streak = empty_addr_streak.saturating_add(1);
                } else {
                    empty_addr_streak = 0;
                }
                // 周期性 server disconnect（4110/4109/4502/4111 等）与拿不到地址
                // 是 FC2 常态，降级为 debug 避免刷屏；其它异常仍保留 warn 便于排查。
                if multi_conn {
                    tracing::info!(channel = %inner.channel_id, "fc2 守护：多连接占用(4512)，退避后重连等旧连接释放");
                } else if is_periodic_disconnect(&e) || e.contains("未返回 WS 地址") {
                    tracing::debug!(channel = %inner.channel_id, error = %e, "fc2 守护 WS 结束，将重连");
                } else {
                    tracing::warn!(channel = %inner.channel_id, error = %e, "fc2 守护 WS 结束，将重连");
                }
                // 连续拿不到 WS 地址达阈值：该频道多半已下播/无效，注销守护退出。
                if empty_addr_streak >= MAX_EMPTY_ADDR_STREAK {
                    tracing::debug!(
                        channel = %inner.channel_id,
                        streak = empty_addr_streak,
                        "fc2 守护：连续拿不到 WS 地址，判定频道失效，注销守护"
                    );
                    remove_if_self(&inner);
                    return;
                }
                if multi_conn {
                    // 多连接占用：下一轮退避至少 MAX(当前, 20s)，给旧连接充裕释放时间。
                    backoff = backoff.max(20);
                }
            }
        }
        // 会话稳定存活过 STABLE_SESSION_SECS 才认为「之前是偶发掉线」，退避复位；
        // 否则保持/加大退避，避免对端风控。
        if started.elapsed() >= Duration::from_secs(STABLE_SESSION_SECS) {
            backoff = INITIAL_BACKOFF_SECS;
        }

        tokio::select! {
            _ = inner.stop.notified() => return,
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF_SECS);
    }
}

/// 注册表里本 channel 是否仍是这一条守护实例（用 ptr_eq 判定，避免误伤被替换的新实例）。
fn registry_owns(inner: &Arc<Inner>) -> bool {
    registry()
        .lock()
        .map(|reg| {
            reg.get(&inner.channel_id)
                .map(|cur| Arc::ptr_eq(cur, inner))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// 若注册表里本 channel 仍是这一条实例，则移除它。
fn remove_if_self(inner: &Arc<Inner>) {
    if let Ok(mut reg) = registry().lock() {
        if let Some(cur) = reg.get(&inner.channel_id) {
            if Arc::ptr_eq(cur, inner) {
                reg.remove(&inner.channel_id);
            }
        }
    }
}

/// FC2 周期性 server disconnect（服务端主动断开连接，重连即可），非致命异常。
/// 4110/4109/4502/4111 等泛化断开码。
fn is_periodic_disconnect(err: &str) -> bool {
    ["code=4110", "code=4109", "code=4502", "code=4111"]
        .iter()
        .any(|c| err.contains(c))
}

enum SessionEnd {
    Stopped,
    Dropped(String),
    /// 房间级受限断开（付费/需登录/多连接等）：不再重连，守护就此结束。
    Terminal(i64),
}

/// 房间级受限的断开码：**这类才是真正不可播**，重连不会成功，只会刷屏，命中则守护终止。
/// 4101 付费、4507 需登录、4508 登录限制（会员/积分房）。
///
/// 注意 **4512 = 多连接限制，不能算 terminal**：它表示「同一 Cookie/房间已有一条
/// control WS 在跑」，是并发占用，不是房间不可播。若把 4512 也当 terminal 让守护
/// 自杀，录制侧会失去守护、自开新 control WS，正好又撞多连接 → 拿到「陪跑死 token」
/// （master 200、子清单/分片全 403）→ 5 次刷新失败 PlaylistErrors 停录，且退避后
/// 重试仍是死 token，形成 403 / 0 字节风暴（实测房间 13471417）。故 4512 交由
/// `SessionEnd::Dropped` 走退避重连，等旧连接释放后守护重新拿回唯一那条 WS。
fn is_terminal_disconnect(code: i64) -> bool {
    matches!(code, 4101 | 4507 | 4508)
}

/// 单条 WS 会话：连上、拉清单、保活循环，直到掉线或 stop。
async fn run_ws_session(inner: &Arc<Inner>) -> SessionEnd {
    let http = inner.kctx.http.clone();

    let base = inner.kctx.host.trim_end_matches('/');
    let mut headers = vec![
        ("referer".to_string(), format!("{base}/")),
        ("origin".to_string(), base.to_string()),
        (
            "accept".to_string(),
            "application/json, text/javascript, */*; q=0.01".to_string(),
        ),
    ];
    let cookie = (inner.kctx.cookie)();
    if !cookie.is_empty() {
        headers.push(("cookie".to_string(), cookie));
    }

    // getControlServer 是表单 POST，必须带 content-type，否则服务端解析不到
    // channel_id → 返回空 url（守护拿不到 WS 地址）。
    let mut post_headers = headers.clone();
    post_headers.push((
        "content-type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    ));

    let orz = (inner.kctx.orz)();
    // `channel_version` 必须是频道真实的 version（每场流的随机 token），不能用
    // 客户端版本串——传错会让 control WS 一握手即被 control_disconnection 4501。
    // 实时取一次；取不到再退回空串（空串 FC2 也接受，实测可正常出清单）。
    let cookie_for_ver = (inner.kctx.cookie)();
    let channel_version =
        super::fc2::fetch_channel_version(http.as_ref(), &cookie_for_ver, &inner.channel_id, base)
            .await
            .unwrap_or_default();
    let body = control_form(&inner.channel_id, &channel_version, &orz);
    let resp = match http
        .post(
            &format!("{base}/api/getControlServer.php"),
            &post_headers,
            body,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return SessionEnd::Dropped(format!("getControlServer 失败: {e}")),
    };
    if !resp.is_success() {
        return SessionEnd::Dropped(format!("getControlServer HTTP {}", resp.status));
    }
    let ctrl: Value = match serde_json::from_slice(&resp.body) {
        Ok(v) => v,
        Err(e) => return SessionEnd::Dropped(format!("getControlServer 非 JSON(疑似限流): {e}")),
    };
    let url = ctrl.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let token = ctrl
        .get("control_token")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let Some(ws_url) = build_control_ws_url(url, token) else {
        return SessionEnd::Dropped("getControlServer 未返回 WS 地址".into());
    };

    tracing::debug!(channel = %inner.channel_id, "fc2 守护：control WS 握手");
    let mut ws = match http.websocket(&ws_url, &headers).await {
        Ok(w) => w,
        Err(e) => return SessionEnd::Dropped(format!("WS 握手失败: {e}")),
    };
    tracing::debug!(channel = %inner.channel_id, "fc2 守护：WS 已连接");

    // 与生产可用的 `fetch_playlist_once` 完全一致：**连上后立即**发一次
    // `get_hls_information`（实测：等 `connect_complete` 再发反而会被服务端
    // 判空闲直接 4501 踢掉；立即发请求才正常回 `_response_`）。
    //
    // 保活关键（对齐参考 `refs/fc2-live-dl-go/fc2/api/api_websocket.go`
    // `HeartbeatLoop`/`heartbeat`）：FC2 服务端**只认 `{"name":"heartbeat"}` 当心跳**，
    // 每 30s 不发就会把连接踢掉（control_disconnection 4110/4109=server disconnection）。
    // 早前这里误用 `get_hls_information` 当心跳，服务端不认 → 约 60s 必被踢 →
    // 守护反复断/重连，重连那几秒没就绪，采集层拿到死 token 子清单 403
    // （=「手动能拉、程序偶发拉不了」的根因）。
    // 故：tick 时发 heartbeat 保活；get_hls_information 只用于刷新 master token
    // （首次 + 每 GET_HLS_REFRESH_SECS 一次），Master 缓存交给采集层复用。
    let mut msg_id: i64 = 1;
    let mut stop_armed = Box::pin(inner.stop.notified());
    let req_hls =
        |id: i64| format!(r#"{{"name":"get_hls_information","arguments":{{}},"id":{id}}}"#);
    let req_hb = |id: i64| format!(r#"{{"name":"heartbeat","arguments":{{}},"id":{id}}}"#);
    if let Err(e) = ws.send_text(&req_hls(msg_id)).await {
        let _ = ws.close().await;
        return SessionEnd::Dropped(format!("WS 请求清单失败: {e}"));
    }
    msg_id += 1;
    let mut next_hls_refresh =
        tokio::time::Instant::now() + Duration::from_secs(GET_HLS_REFRESH_SECS);
    let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(KEEPALIVE_INTERVAL_SECS);
    loop {
        let beat_in = next_beat.saturating_duration_since(tokio::time::Instant::now());
        let tick = tokio::time::sleep(beat_in);
        tokio::select! {
            _ = &mut stop_armed => {
                let _ = ws.close().await;
                return SessionEnd::Stopped;
            }
            _ = tick => {
                // 发 heartbeat 保活（FC2 唯一认的心跳）。
                if let Err(e) = ws.send_text(&req_hb(msg_id)).await {
                    let _ = ws.close().await;
                    return SessionEnd::Dropped(format!("WS 心跳 send 失败: {e}"));
                }
                msg_id += 1;
                // 到点再补发 get_hls_information 刷新 master token（token 短命）。
                if tokio::time::Instant::now() >= next_hls_refresh {
                    if let Err(e) = ws.send_text(&req_hls(msg_id)).await {
                        let _ = ws.close().await;
                        return SessionEnd::Dropped(format!("WS 刷新清单 send 失败: {e}"));
                    }
                    msg_id += 1;
                    next_hls_refresh = tokio::time::Instant::now()
                        + Duration::from_secs(GET_HLS_REFRESH_SECS);
                }
                next_beat = tokio::time::Instant::now() + Duration::from_secs(KEEPALIVE_INTERVAL_SECS);
            }
            msg = ws.recv_text() => {
                match msg {
                    Some(Ok(t)) => {
                        match message_kind(&t) {
                            // 保留兼容：有的会话会发 connect_complete，收到也无妨。
                            MsgKind::ConnectComplete => {}
                            MsgKind::HlsInfo(url, quality) => {
                                // 缓存 master 清单地址，供采集层直接复用（WS 活着 → 子清单有效）。
                                if let Ok(mut g) = inner.playlist.lock() {
                                    *g = Some((vigilrec_net::now_ms(), url.clone(), quality));
                                }
                                tracing::debug!(channel = %inner.channel_id, quality, url_len = url.len(), "fc2 守护：缓存 master");
                            }
                            MsgKind::Other => {}
                            MsgKind::Disconnect(code) => {
                                let _ = ws.close().await;
                                // 权限/受限类码：付费(4101)、需登录(4507)、多连接(4512)、
                                // 登录限制(4508) 等——房间级受限，重连毫无意义且会刷屏。
                                // 直接结束守护（Terminal），不再退避重试；房间恢复可播后由
                                // 下一次录制重新 acquire。
                                if is_terminal_disconnect(code) {
                                    return SessionEnd::Terminal(code);
                                }
                                return SessionEnd::Dropped(format!("WS control_disconnection code={code}"));
                            }
                        }
                        continue
                    }
                    Some(Err(e)) => {
                        let _ = ws.close().await;
                        return SessionEnd::Dropped(format!("WS recv 失败: {e}"));
                    }
                    None => {
                        let _ = ws.close().await;
                        return SessionEnd::Dropped("WS 被对端关闭".into());
                    }
                }
            }
        }
    }
}

/// WS 消息分类（守护只关心这几类）。
enum MsgKind {
    ConnectComplete,
    Disconnect(i64),
    HlsInfo(String, i64),
    Other,
}

fn message_kind(text: &str) -> MsgKind {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return MsgKind::Other;
    };
    match v.get("name").and_then(|x| x.as_str()).unwrap_or("") {
        "connect_complete" => MsgKind::ConnectComplete,
        "control_disconnection" => {
            let code = v
                .get("arguments")
                .and_then(|a| a.get("code"))
                .and_then(|c| c.as_i64())
                .unwrap_or(0);
            MsgKind::Disconnect(code)
        }
        "_response_" => {
            let args = v.get("arguments").cloned().unwrap_or_default();
            match super::fc2::parse_hls_response(&args) {
                Some((url, quality)) => MsgKind::HlsInfo(url, quality),
                None => MsgKind::Other,
            }
        }
        _ => MsgKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fc2_platform_may_acquire_keeper() {
        assert!(fc2_platform("fc2"));
        assert!(fc2_platform("FC2"));
        assert!(!fc2_platform("douyin"));
        assert!(!fc2_platform("pandatv"));
        assert!(!fc2_platform(""));
    }

    #[test]
    fn message_kind_classifies_known_names() {
        assert!(matches!(
            message_kind(r#"{"name":"connect_complete","arguments":{}}"#),
            MsgKind::ConnectComplete
        ));
        assert!(matches!(
            message_kind(r#"{"name":"control_disconnection","arguments":{"code":4501}}"#),
            MsgKind::Disconnect(4501)
        ));
        assert!(matches!(
            message_kind(r#"{"name":"_response_","arguments":{}}"#),
            MsgKind::Other
        ));
        // 非 JSON 不 panic，归为 Other。
        assert!(matches!(message_kind("garbage"), MsgKind::Other));
    }

    #[test]
    fn build_control_ws_url_appends_token_with_correct_separator() {
        use super::super::fc2::build_control_ws_url;
        // 无 query → 用 ?
        assert_eq!(
            build_control_ws_url("wss://h/control/channels/1", "a.b"),
            Some("wss://h/control/channels/1?control_token=a.b".to_string())
        );
        // 已有 query → 用 &
        assert_eq!(
            build_control_ws_url("wss://h/x?y=1", "tok"),
            Some("wss://h/x?y=1&control_token=tok".to_string())
        );
        // url 为空 → None
        assert_eq!(build_control_ws_url("  ", "tok"), None);
    }
}
