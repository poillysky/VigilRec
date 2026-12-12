//! 代理诊断 API（`docs/3-专题/22-代理与网络穿透.md` §4、§8）。
//!
//! 三个端点：
//!
//! - `GET  /api/proxy/status`：三条腿当前生效的代理（**已脱敏**）、兜底策略、
//!   备份数量、降级计数、代数。前端设置页与 `/api/config` 的代理段共用这份
//!   数据，避免前端自己拼脱敏规则（拼错一次就把 token 显示在页面上）。
//! - `POST /api/proxy/test`：对某条腿做一次真实探测，回延迟 / 出口 IP / 出口
//!   地区 / 失败分类 / 处置建议（22§4.1）。
//! - `POST /api/proxy/reload`：手动触发一次分腿热加载（改完 `config.yml`
//!   文件后不重启进程也能生效；正常情况下 `PUT /api/config` 已经自动做了）。
//! - `PUT  /api/proxy/auth`：**成对**写某条腿的代理认证。
//!
//! **为什么认证要有独立端点**：`net.proxy_auth.<leg>` 的校验是「username 与
//! password 必须同时非空或同时为空」（`crates/config/src/validate.rs` 的
//! `validate_net`）。而 `PUT /api/config` 一次只写一个字段——先写 username 时
//! password 还是空，校验直接拒；先写 password 同理。两个字段分两次写永远
//! 写不进去。这不是前端的问题，是「成对约束」与「单字段接口」的固有冲突，
//! 只能在接口层给一个原子写入口。
//!
//! **为什么探测不复用生产客户端**：生产客户端有连接池，第二次探测会命中
//! 已建好的连接，测出来的是「上次能不能连」而不是「现在能不能连」。代理
//! 挂掉时连接池里的旧连接可能还没被发现失效，探测会误报 ok。

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

/// 探测默认目标（Cloudflare trace：回 `ip=` 与 `loc=`）。
///
/// 直接复用 `net::proxy_probe` 的同一份常量：手动探测（本模块）与周期探测
/// （`net::proxy_probe`）必须用同一个目标，否则改一处漏一处、两套探测口径漂移。
pub use vigilrec_net::proxy_probe::DEFAULT_TRACE_URL;

/// 单次探测超时（22§4.1：8s）。
///
/// 同样以 `net::proxy_probe::DEFAULT_PROBE_TIMEOUT` 为唯一真相源，避免手动
/// test 与周期探测各写一份超时后漂移。
pub const PROBE_TIMEOUT_SECS: u64 = vigilrec_net::proxy_probe::DEFAULT_PROBE_TIMEOUT.as_secs();

/// 代理状态响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyStatus {
    /// 代数（每次热加载自增，前端据此判断「改完生效了没」）。
    pub generation: u64,
    /// 兜底策略：`direct` / `fail`。
    pub fallback: String,
    /// 备份代理数量。
    pub backups: usize,
    /// 三腿状态。
    pub legs: Vec<LegStatus>,
    /// 累计降级次数。
    pub degraded_total: u64,
}

/// 单腿状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegStatus {
    /// 腿名。
    pub leg: String,
    /// 是否直连。
    pub direct: bool,
    /// 脱敏后的代理地址（直连时为空串）。
    pub endpoint: String,
    /// 是否配置了独立认证（**只说有没有，不给内容**）。
    pub has_auth: bool,
    /// 该腿累计降级次数。
    pub degraded: u64,
    /// 最近一次探测结果（从未探测过时为 `None`）。
    ///
    /// PX-6 周期任务与手动 `/api/proxy/test` 都会写这份缓存，运维不必连点
    /// 两次 test 才知道「代理现在到底通不通、出口在哪」。
    pub last_probe: Option<LastProbe>,
}

/// 最近一次单腿探测结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastProbe {
    /// 探测时刻（ms）。
    pub at_ms: i64,
    /// 是否直连。
    pub direct: bool,
    /// 链路是否连通。
    pub ok: bool,
    /// 总耗时（毫秒）。
    pub latency_ms: i64,
    /// 目标站状态码。
    pub status: Option<u16>,
    /// 出口 IP。
    pub exit_ip: Option<String>,
    /// 出口地区码。
    pub exit_loc: Option<String>,
    /// 失败分类短名。
    pub failure: String,
    /// 处置建议。
    pub hint: String,
    /// 原始错误（已脱敏）。
    pub error: Option<String>,
    /// 本次触发的出口漂移。
    pub drift: Option<DriftInfo>,
}

/// 出口漂移信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftInfo {
    /// 告警键（`proxy_exit_mismatch` 等）。
    pub kind: String,
    /// 中文说明。
    pub message: String,
}

/// 周期探测默认间隔（秒）。
///
/// 10 分钟：足以在代理半夜挂掉/换 IP 后及时告警，又不会让诊断请求本身变成
/// 额外负担（三腿顺序探测，每腿一次 trace）。
pub const PERIODIC_PROBE_INTERVAL_SECS: u64 = 600;

/// 周期探测间隔（环境变量可覆写）。
///
/// 不塞进 `config.yml`：探测节拍是排障/压测旋钮，新增字段会破坏配置与旧 Go
/// 1:1 的红线（与 `process_sample_interval` 同一取舍）。
pub fn periodic_probe_interval() -> Duration {
    std::env::var("VIGILREC_PROXY_PROBE_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs >= 30)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(PERIODIC_PROBE_INTERVAL_SECS))
}

/// 探测请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProbeRequest {
    /// 要测哪条腿（`api`/`cdn`/`browse`）。
    pub leg: Option<String>,
    /// 覆盖探测目标（空 = Cloudflare trace）。
    pub target: Option<String>,
    /// 是否测直连而不是该腿的代理（用于确认「直连本来通不通」）。
    #[serde(default)]
    pub direct: bool,
}

/// 装配路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/proxy/status", get(proxy_status))
        .route("/api/proxy/test", post(proxy_test))
        .route("/api/proxy/reload", post(proxy_reload))
        .route("/api/proxy/auth", axum::routing::put(proxy_set_auth))
}

/// 写某条腿的代理认证请求体。
#[derive(Debug, Clone, Deserialize)]
pub struct AuthRequest {
    /// 腿名：`api` / `cdn` / `browse`。
    pub leg: String,
    /// 用户名。空串表示清除该腿认证。
    pub username: String,
    /// 密码。空串表示清除该腿认证。
    pub password: String,
    /// 期望的配置版本号（乐观锁）。不传则跳过版本检查。
    #[serde(default)]
    pub version: Option<u64>,
}

/// `PUT /api/proxy/auth`。
///
/// 成对写入，写完立即热加载代理。
///
/// **为什么走 `ConfigEditor::mutate` 而不是两次 `update`**：`net.proxy_auth.<leg>`
/// 的校验是「username 与 password 必须同时非空或同时为空」
/// （`crates/config/src/validate.rs` 的 `validate_net`）。`update` 每次只写一个字
/// 段、每次都跑一遍 `validate`，所以第一次写必然被拒——不管先写哪个。这不是
/// 前端能绕的，是「成对约束」与「单字段接口」的固有冲突。
///
/// `mutate` 在**同一把锁**里读-改-写整份配置、最后只 `validate` 一次，天然
/// 适合这种原子对。也不会有「写了一半」的中间态落盘。
async fn proxy_set_auth(
    State(st): State<Arc<AppState>>,
    Json(req): Json<AuthRequest>,
) -> ApiResult<Json<Value>> {
    if !matches!(req.leg.as_str(), "api" | "cdn" | "browse" | "upload") {
        return Err(ApiError::bad_request(
            codes::PROXY_BAD_LEG,
            format!("未知腿 `{}`；只允许 api / cdn / browse / upload", req.leg),
        ));
    }
    let user = req.username.trim().to_string();
    let pass = req.password.clone();
    // 成对约束先判一次：让错误信息直指「要同时填」，而不是等 `validate`
    // 抛「net.proxy_auth.cdn 取值非法」让用户猜是哪个字段。
    if user.is_empty() != pass.is_empty() {
        return Err(ApiError::bad_request(
            codes::PROXY_AUTH_INCOMPLETE,
            "用户名与密码必须同时提供（都填或都留空）",
        ));
    }
    if let Some(submitted) = req.version {
        let now = st.config.version();
        if submitted != now {
            return Err(ApiError::conflict(
                codes::CONFIG_VERSION_CONFLICT,
                format!("版本冲突：提交 {submitted}，当前 {now}"),
            ));
        }
    }

    let leg = req.leg.clone();
    let out = st
        .config
        .mutate(|cfg| {
            let cred = match leg.as_str() {
                "api" => &mut cfg.net.proxy_auth.api,
                "cdn" => &mut cfg.net.proxy_auth.cdn,
                "browse" => &mut cfg.net.proxy_auth.browse,
                "upload" => &mut cfg.net.proxy_auth.upload,
                _ => return Ok(false),
            };
            if cred.username == user && cred.password == pass {
                return Ok(false);
            }
            cred.username = user;
            cred.password = pass;
            Ok(true)
        })
        .map_err(ApiError::from)?;

    let proxy = if out.changed {
        crate::app::reload_proxy(&st)
            .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
            .map_err(|e| e.to_string())
    } else {
        Ok(Value::Null)
    };
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "proxy": proxy,
    })))
}

/// `GET /api/proxy/status`。
async fn proxy_status(State(st): State<Arc<AppState>>) -> Json<ProxyStatus> {
    let reg = &st.legs;
    let legs = vigilrec_net::ProxyLeg::ALL
        .iter()
        .map(|leg| {
            let cfg = reg.configured(*leg);
            LegStatus {
                leg: leg.as_str().to_string(),
                direct: cfg.is_direct(),
                endpoint: cfg.masked(),
                has_auth: cfg.auth().is_some(),
                degraded: reg.degrade().count(*leg),
                last_probe: st.last_probe(*leg),
            }
        })
        .collect();
    Json(ProxyStatus {
        generation: reg.generation(),
        fallback: reg.fallback().as_str().to_string(),
        backups: reg.backups().len(),
        legs,
        degraded_total: reg.degrade().total(),
    })
}

/// `POST /api/proxy/test`。
async fn proxy_test(
    State(st): State<Arc<AppState>>,
    body: Option<Json<ProbeRequest>>,
) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let leg = match req.leg.as_deref() {
        Some(raw) => vigilrec_net::ProxyLeg::parse(raw).ok_or_else(|| {
            ApiError::bad_request(
                codes::PROXY_BAD_LEG,
                format!("未知代理腿 `{raw}`，只支持 api / cdn / browse / upload"),
            )
        })?,
        // 省略时测 cdn 腿：录制数据面最常出问题，也是用户最想确认的那条。
        None => vigilrec_net::ProxyLeg::Cdn,
    };
    let target = req
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());

    // 目标也要过出站校验：这个端点能被前端调用，若允许任意 URL 就成了
    // 一个从服务器侧发起的 SSRF 跳板（`http://127.0.0.1:6379` 之类）。
    if let Some(t) = target {
        vigilrec_config::security::validate_outbound_url(t).map_err(|e| {
            ApiError::bad_request(
                codes::PROXY_BAD_TARGET,
                format!("探测目标非法：{}", e.message()),
            )
        })?;
    }

    // 与周期任务共用同一份「探测 → 漂移判定 → 通知 → 缓存」实现。
    let endpoint = if req.direct {
        String::new()
    } else {
        st.legs.configured(leg).masked()
    };
    let outcome = probe_leg(&st, leg, req.direct, target).await;

    Ok(Json(json!({
        "leg": leg.as_str(),
        "direct": outcome.direct,
        "endpoint": endpoint,
        "ok": outcome.ok,
        "latency_ms": outcome.latency_ms,
        "status": outcome.status,
        "exit_ip": outcome.exit_ip,
        "exit_loc": outcome.exit_loc,
        "failure": outcome.failure,
        "hint": outcome.hint,
        "error": outcome.error,
        "drift": outcome.drift,
    })))
}

/// 探测一条腿并把结果写进 `AppState` 缓存（PX-6 周期任务与手动 test 共用）。
///
/// 两条触发路径共用同一份「探测 → 漂移判定 → 通知」实现：否则周期任务和
/// 手动 test 各写一套，漂移判定口径迟早漂移。
pub async fn probe_leg(
    st: &AppState,
    leg: vigilrec_net::ProxyLeg,
    direct: bool,
    target: Option<&str>,
) -> LastProbe {
    let cfg = st.legs.configured(leg);
    let proxy = if direct { None } else { Some(cfg) };
    let profile = vigilrec_net::ClientProfile::browser(&st.profile_name);
    let probe = vigilrec_net::probe_proxy(
        profile,
        proxy.as_ref().map(|c| c.url_only()),
        target,
        Some(Duration::from_secs(PROBE_TIMEOUT_SECS)),
    )
    .await;
    let drift = record_drift(st, leg, &probe);
    let outcome = LastProbe {
        at_ms: i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0),
        direct: proxy.as_ref().map(|c| c.is_direct()).unwrap_or(true),
        ok: probe.ok,
        latency_ms: probe.latency_ms,
        status: probe.status,
        exit_ip: probe.exit_ip,
        exit_loc: probe.exit_loc,
        failure: probe.failure.as_str().to_string(),
        hint: probe.hint,
        error: probe.error,
        drift,
    };
    st.record_last_probe(leg, outcome.clone());
    outcome
}

/// 出口漂移判定 + 通知（探测成功且有出口 IP 时才生效）。
fn record_drift(
    st: &AppState,
    leg: vigilrec_net::ProxyLeg,
    probe: &vigilrec_net::ProxyProbe,
) -> Option<DriftInfo> {
    if !probe.ok {
        return None;
    }
    let ip = probe.exit_ip.as_deref()?;
    let loc = probe.exit_loc.clone().unwrap_or_default();
    let expected = st
        .config
        .store()
        .load_full()
        .net
        .proxies
        .expected_exit_loc
        .clone();
    let expected = if expected.trim().is_empty() {
        None
    } else {
        Some(expected.as_str())
    };
    let drift = st.exits.observe(leg, ip, &loc, expected)?;
    // 漂移要进通知中心与外部渠道：IP 变了通常意味着几小时后被封。
    let ev = vigilrec_notify::drift_event(
        &drift,
        leg,
        i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0),
    );
    st.spawn_notify(ev);
    Some(DriftInfo {
        kind: drift.alert_key().to_string(),
        message: drift.message(),
    })
}

/// `POST /api/proxy/reload`：按当前配置重建三腿客户端。
async fn proxy_reload(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let report = crate::app::reload_proxy(&st).map_err(|e| {
        // 配置非法是用户可修的问题，回 400 而不是 500——500 会让前端弹
        // 「后端崩了」并可能触发自动重试，把同一个错误刷满日志。
        ApiError::bad_request(codes::PROXY_RELOAD_FAILED, format!("代理热加载失败：{e}"))
    })?;
    // 「按当前配置重建」也包括 ECH 池：手改过 `net.ech_hosts` 后来点这里，
    // 期望和 `PUT /api/config` 一样生效（未变化时是 no-op）。
    crate::app::reload_ech(&st);
    Ok(Json(json!({
        "changed": report.changed.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        "direct": report.direct.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        "generation": report.generation,
        "summary": report.summary(),
    })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn default_probe_target_is_cloudflare_trace() {
        assert_eq!(
            DEFAULT_TRACE_URL,
            "https://www.cloudflare.com/cdn-cgi/trace"
        );
        assert_eq!(PROBE_TIMEOUT_SECS, 8);
    }

    /// PX-6 周期探测：默认 10 分钟，且低到 30s 以下的环境变量被忽略。
    #[test]
    fn periodic_probe_interval_has_sane_default() {
        assert_eq!(PERIODIC_PROBE_INTERVAL_SECS, 600);
        assert!(periodic_probe_interval() >= Duration::from_secs(30));
    }

    #[test]
    fn probe_request_defaults_to_cdn_leg() {
        let req = ProbeRequest::default();
        assert!(req.leg.is_none());
        assert!(!req.direct);
        let leg = match req.leg.as_deref() {
            Some(raw) => vigilrec_net::ProxyLeg::parse(raw).unwrap(),
            None => vigilrec_net::ProxyLeg::Cdn,
        };
        assert_eq!(leg, vigilrec_net::ProxyLeg::Cdn);
    }

    #[test]
    fn unknown_leg_is_rejected() {
        assert!(vigilrec_net::ProxyLeg::parse("api").is_some());
        assert!(vigilrec_net::ProxyLeg::parse("smtp").is_none());
    }

    /// 探测目标必须过出站白名单：这个端点若允许任意 URL，就是一个
    /// 服务器侧发起的 SSRF 跳板。
    #[test]
    fn probe_target_must_be_http() {
        for bad in [
            "file:///etc/passwd",
            "gopher://127.0.0.1:6379",
            "javascript:x",
        ] {
            assert!(
                vigilrec_config::security::validate_outbound_url(bad).is_err(),
                "{bad} 应被拒绝"
            );
        }
        assert!(vigilrec_config::security::validate_outbound_url("https://example.com").is_ok());
    }

    #[test]
    fn status_shape_has_all_four_legs() {
        let legs: Vec<LegStatus> = vigilrec_net::ProxyLeg::ALL
            .iter()
            .map(|leg| LegStatus {
                leg: leg.as_str().to_string(),
                direct: true,
                endpoint: String::new(),
                has_auth: false,
                degraded: 0,
                last_probe: None,
            })
            .collect();
        assert_eq!(legs.len(), 4);
        assert_eq!(legs[0].leg, "api");
        assert_eq!(legs[2].leg, "browse");
        assert_eq!(legs[3].leg, "upload");
    }
}
