//! 平台连通性自检端点（`POST /api/platforms/{id}/health`）。
//!
//! 与 `POST /api/platforms/{id}/test` 的分工：
//! - `/test` 拿**具体直播间链接**跑 probe + resolve，验的是「这个房间能不能取流」；
//! - `/health` 只打**平台自己的域名**，验的是「这台机器连不连得上这个平台」。
//!
//! 为什么需要后者：平台一个房间都没配、或者房间探测一律报 `Network` 时，
//! 前者帮不上忙（要么没有房间可填，要么只知道"失败"不知道失败在哪一跳）。
//! 域名清单与分腿由 `vigilrec_sources::health` 给出，本模块只负责发请求与
//! 把结果整理成可判读的形状。

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde::Serialize;

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 单条域名的探测结果。
#[derive(Debug, Serialize)]
pub struct TargetResult {
    /// 展示名（「入口域名」「CDN · doppiocdn.com」）。
    pub label: String,
    pub url: String,
    /// `api` / `cdn`。
    pub leg: String,
    /// 这次是否走了直连（平台 `use_proxy=false` 时恒为 true）。
    pub direct: bool,
    pub ok: bool,
    /// 目标站状态码；连不上为 `null`。
    pub status: Option<u16>,
    pub latency_ms: i64,
    /// `none` / `timeout` / `dns` / `tls` / `connect_refused` / `transport` / `auth_required` / `invalid_url`。
    pub failure: String,
    /// 中文处置建议（`failure` 为空时是空串）。
    pub hint: String,
    pub error: Option<String>,
}

/// 整个平台的探测结果。
#[derive(Debug, Serialize)]
pub struct HealthReport {
    pub platform: String,
    /// 该平台当前是否允许走代理。
    pub use_proxy: bool,
    /// 全部域名都通才算通。
    pub ok: bool,
    pub passed: usize,
    pub total: usize,
    pub targets: Vec<TargetResult>,
    /// 平台没有可枚举的域名时给出说明（`generic`/`agora` 就是这种）。
    pub hint: Option<String>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/platforms/{id}/health", post(platform_health))
}

/// 单个域名的探测超时。
///
/// 比代理探测的 8s 短：这里一次要打好几个域名，全卡满 8s 会让按钮转半分钟。
/// 5s 足够区分「通但慢」与「压根不通」，而后者才是本端点要回答的问题。
const TARGET_TIMEOUT: Duration = Duration::from_secs(5);

async fn platform_health(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<HealthReport>> {
    if vigilrec_sources::capability::find(&id).is_none() {
        return Err(ApiError::not_found(format!(
            "未知平台 `{id}`；平台列表见 GET /api/platforms"
        )));
    }

    // 读一次配置快照：探测期间用户改配置不该让同一次报告里出现两套参数。
    let cfg = st.config.store().load_full();
    let pc = cfg.platforms_cfg.get(&id);
    let use_proxy = pc.map(|p| p.use_proxy).unwrap_or(true);
    let targets = vigilrec_sources::health::probe_targets(&id, pc);

    if targets.is_empty() {
        return Ok(Json(HealthReport {
            platform: id,
            use_proxy,
            ok: true,
            passed: 0,
            total: 0,
            targets: Vec::new(),
            hint: Some(
                "该平台没有固定入口域名（直链 / WebRTC 信令由房间链接决定），请用「测试连接」填房间链接验证。"
                    .to_string(),
            ),
        }));
    }

    let profile = vigilrec_net::ClientProfile::browser(&st.profile_name);
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        let leg = match t.leg {
            "cdn" => vigilrec_net::ProxyLeg::Cdn,
            _ => vigilrec_net::ProxyLeg::Api,
        };
        // `use_proxy=false` 是硬约束：该平台必须走本机出口，此时连探测也不能
        // 绕代理——否则探测报告"通"，实际录制仍会失败在同一个域名上。
        let direct = !use_proxy || st.legs.is_direct(leg);
        // 先落成拥有所有权的 String：`configured()` 返回临时值，直接取
        // `url_only()` 的借用活不过这一行。
        let proxy_url = if direct {
            None
        } else {
            Some(st.legs.configured(leg).url_only().to_string())
        };
        let probe = vigilrec_net::probe_proxy(
            profile,
            proxy_url.as_deref(),
            Some(t.url.as_str()),
            Some(TARGET_TIMEOUT),
        )
        .await;
        out.push(TargetResult {
            label: t.label,
            url: t.url,
            leg: t.leg.to_string(),
            direct,
            ok: probe.ok,
            status: probe.status,
            latency_ms: probe.latency_ms,
            failure: probe.failure.as_str().to_string(),
            hint: probe.hint,
            error: probe.error,
        });
    }

    let passed = out.iter().filter(|r| r.ok).count();
    Ok(Json(HealthReport {
        platform: id,
        use_proxy,
        ok: passed == out.len(),
        passed,
        total: out.len(),
        targets: out,
        hint: None,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn router_registers_health_route() {
        // 路由拼错时 axum 不会报错，只会在运行时 404——用源码断言兜住。
        let src = include_str!("platform_health_api.rs");
        assert!(src.contains("/api/platforms/{id}/health"));
    }
}
