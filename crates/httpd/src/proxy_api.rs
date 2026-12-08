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
use crate::error::{ApiError, ApiResult};

/// 探测默认目标（Cloudflare trace：回 `ip=` 与 `loc=`）。
pub const DEFAULT_TRACE_URL: &str = "https://www.cloudflare.com/cdn-cgi/trace";

/// 单次探测超时（22§4.1：8s）。
pub const PROBE_TIMEOUT_SECS: u64 = 8;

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
    if !matches!(req.leg.as_str(), "api" | "cdn" | "browse") {
        return Err(ApiError::bad_request(
            "proxy.bad_leg",
            format!("未知腿 `{}`；只允许 api / cdn / browse", req.leg),
        ));
    }
    let user = req.username.trim().to_string();
    let pass = req.password.clone();
    // 成对约束先判一次：让错误信息直指「要同时填」，而不是等 `validate`
    // 抛「net.proxy_auth.cdn 取值非法」让用户猜是哪个字段。
    if user.is_empty() != pass.is_empty() {
        return Err(ApiError::bad_request(
            "proxy.auth_incomplete",
            "用户名与密码必须同时提供（都填或都留空）",
        ));
    }
    if let Some(submitted) = req.version {
        let now = st.config.version();
        if submitted != now {
            return Err(ApiError::conflict(
                "config.version_conflict",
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
                _ => &mut cfg.net.proxy_auth.browse,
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
                "proxy.bad_leg",
                format!("未知代理腿 `{raw}`，只支持 api / cdn / browse"),
            )
        })?,
        // 省略时测 cdn 腿：录制数据面最常出问题，也是用户最想确认的那条。
        None => vigilrec_net::ProxyLeg::Cdn,
    };
    let cfg = st.legs.configured(leg);
    let proxy = if req.direct { None } else { Some(cfg) };
    let target = req
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());

    // 目标也要过出站校验：这个端点能被前端调用，若允许任意 URL 就成了
    // 一个从服务器侧发起的 SSRF 跳板（`http://127.0.0.1:6379` 之类）。
    if let Some(t) = target {
        vigilrec_config::security::validate_outbound_url(t).map_err(|e| {
            ApiError::bad_request("proxy.bad_target", format!("探测目标非法：{}", e.message()))
        })?;
    }

    let profile = vigilrec_net::ClientProfile::browser(&st.profile_name);
    let probe = vigilrec_net::probe_proxy(
        profile,
        proxy.as_ref().map(|c| c.url_only()),
        target,
        Some(Duration::from_secs(PROBE_TIMEOUT_SECS)),
    )
    .await;

    // 出口漂移判定（PX-6）：只在探测成功且有出口 IP 时有意义。
    let mut drift = Value::Null;
    if probe.ok {
        if let Some(ip) = probe.exit_ip.as_deref() {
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
            if let Some(d) = st.exits.observe(leg, ip, &loc, expected) {
                drift = json!({
                    "kind": d.alert_key(),
                    "message": d.message(),
                });
                // 漂移要进通知中心与外部渠道：IP 变了通常意味着几小时后被封。
                let ev = vigilrec_notify::drift_event(
                    &d,
                    leg,
                    i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0),
                );
                st.spawn_notify(ev);
            }
        }
    }

    Ok(Json(json!({
        "leg": leg.as_str(),
        "direct": proxy.as_ref().map(|c| c.is_direct()).unwrap_or(true),
        "endpoint": proxy.as_ref().map(|c| c.masked()).unwrap_or_default(),
        "ok": probe.ok,
        "latency_ms": probe.latency_ms,
        "status": probe.status,
        "exit_ip": probe.exit_ip,
        "exit_loc": probe.exit_loc,
        "failure": probe.failure.as_str(),
        "hint": probe.hint,
        "error": probe.error,
        "drift": drift,
    })))
}

/// `POST /api/proxy/reload`：按当前配置重建三腿客户端。
async fn proxy_reload(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let report = crate::app::reload_proxy(&st).map_err(|e| {
        // 配置非法是用户可修的问题，回 400 而不是 500——500 会让前端弹
        // 「后端崩了」并可能触发自动重试，把同一个错误刷满日志。
        ApiError::bad_request("proxy.reload_failed", format!("代理热加载失败：{e}"))
    })?;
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
    fn status_shape_has_all_three_legs() {
        let legs: Vec<LegStatus> = vigilrec_net::ProxyLeg::ALL
            .iter()
            .map(|leg| LegStatus {
                leg: leg.as_str().to_string(),
                direct: true,
                endpoint: String::new(),
                has_auth: false,
                degraded: 0,
            })
            .collect();
        assert_eq!(legs.len(), 3);
        assert_eq!(legs[0].leg, "api");
        assert_eq!(legs[2].leg, "browse");
    }
}
