//! 告警渠道诊断 API（`docs/4-运维/20-执行与运维.md` §1、`18-通知与告警分发` §9）。
//!
//! - `GET  /api/alert/status`：当前渠道清单（已脱敏）+ 过滤表 + 去重窗口 + 统计。
//! - `POST /api/alert/test`：逐个渠道发一条测试消息，回逐渠道结果。
//!
//! # 为什么测试必须逐渠道返回
//!
//! `20§1` 的验收门禁第 5 条要求「禁用/删除渠道后结果数量同步减少」。这句话
//! 只有在结果按渠道一条条列出来时才能验——回一个 `{ok:false}` 无法区分
//! 「三个渠道全挂」与「只挂了 Discord」，用户只能挨个删渠道试。
//!
//! # 为什么测试不写通知中心
//!
//! 用户点的是「测试渠道」。往通知中心塞一条「测试消息」会让未读计数变脏，
//! 而他真正想确认的是外部渠道通不通。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

/// 测试消息正文（刻意带时间戳：用户收到后能确认「就是刚才那一次」）。
pub const TEST_DETAIL_PREFIX: &str = "这是一条测试消息，收到说明渠道配置正确";

/// 单次测试的总超时（秒）。
///
/// `SEND_TIMEOUT=8s` + 两次重试退避 `0.5s`/`1.5s`，最坏 `8*3+2=26s`；
/// 再加一层 30s 兜底，避免某个渠道卡在 DNS 上让整个请求挂到反向代理超时。
pub const TEST_TOTAL_TIMEOUT_SECS: u64 = 30;

/// 渠道状态项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelStatus {
    /// 渠道标签（`{kind}#{id_suffix}`，已脱敏）。
    pub label: String,
    /// 渠道类型。
    pub kind: String,
}

/// 告警状态响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertStatus {
    /// 渠道数量。
    pub channels: usize,
    /// 渠道清单。
    pub list: Vec<ChannelStatus>,
    /// `alert.notify_on`（空 = 不过滤）。
    pub notify_on: Vec<String>,
    /// 去重窗口（毫秒）。
    pub min_interval_ms: i64,
    /// 去重表当前条目数。
    pub dedupe_entries: usize,
    /// 累计收到的事件数。
    pub received: u64,
    /// 被过滤的数量。
    pub filtered: u64,
    /// 被去重的数量。
    pub deduped: u64,
    /// 成功投递数（按渠道计）。
    pub sent: u64,
    /// 失败数（按渠道计）。
    pub failed: u64,
}

/// 测试请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TestRequest {
    /// 只测指定渠道（按 `label` 精确匹配；空 = 全部）。
    ///
    /// 有这个字段是因为排查时最常见的场景是「刚加了一个渠道，只想测它，
    /// 不想再收三条别人的测试消息」。
    pub only: Option<String>,
}

/// 装配路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/alert/status", get(alert_status))
        .route("/api/alert/test", post(alert_test))
        .route("/api/alert/config", post(alert_update))
}

/// `POST /api/alert/config`：整体替换告警配置并即时热重载。
///
/// 响应只回渠道数量与版本号，**不回显 webhook / 渠道 url / extra**——
/// 这些值可能就是机器人 token（红线 5）。掩码 `***` 的语义在
/// [`crate::state::apply_update`] 的 `alert` 分支处理：同下标沿用旧值。
async fn alert_update(
    State(st): State<Arc<AppState>>,
    Json(body): Json<vigilrec_config::AlertConfig>,
) -> ApiResult<Json<Value>> {
    let value = serde_json::to_value(&body).map_err(|e| {
        ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            codes::ALERT_BAD_CONFIG,
            format!("告警配置序列化失败：{e}"),
        )
    })?;
    let outcome = st.config.update(&crate::state::FieldUpdate {
        field: "alert".into(),
        value,
        version: None,
    })?;
    let cfg = st.config.store().load_full();
    let (before, after) = st.notify.reload(&cfg.alert);
    Ok(Json(json!({
        "ok": true,
        "changed": outcome.changed,
        "version": outcome.version,
        "before": before,
        "channels": after,
    })))
}

/// `GET /api/alert/status`。
async fn alert_status(State(st): State<Arc<AppState>>) -> Json<AlertStatus> {
    let snap = st.notify.snapshot();
    let list: Vec<ChannelStatus> = snap
        .channels
        .iter()
        .map(|label| ChannelStatus {
            label: label.clone(),
            // 标签形如 `telegram#123456`，`#` 前即渠道类型。
            kind: label.split('#').next().unwrap_or("generic").to_string(),
        })
        .collect();
    Json(AlertStatus {
        channels: list.len(),
        list,
        notify_on: snap.notify_on,
        min_interval_ms: snap.min_interval_ms,
        dedupe_entries: snap.dedupe_entries,
        received: snap.stats.received,
        filtered: snap.stats.filtered,
        deduped: snap.stats.deduped,
        sent: snap.stats.sent,
        failed: snap.stats.failed,
    })
}

/// `POST /api/alert/test`。
async fn alert_test(
    State(st): State<Arc<AppState>>,
    body: Option<Json<TestRequest>>,
) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let dispatcher = st.notify.current();
    let labels = dispatcher.channel_labels();
    if labels.is_empty() {
        // 没配渠道不是错误，但要让前端能明确提示「先去配一个渠道」。
        return Ok(Json(json!({
            "ok": false,
            "channels": 0,
            "results": [],
            "hint": "尚未配置任何告警渠道（alert.channels 为空）",
        })));
    }
    if let Some(only) = req.only.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !labels.iter().any(|l| l == only) {
            return Err(ApiError::new(
                axum::http::StatusCode::NOT_FOUND,
                codes::ALERT_UNKNOWN_CHANNEL,
                format!("没有名为 `{only}` 的渠道"),
            ));
        }
    }

    let now = i64::try_from(vigilrec_config::obs::now_wall_ms()).unwrap_or(0);
    let ev = vigilrec_notify::Event::new(
        vigilrec_notify::AlertKind::DiskLow,
        format!("{TEST_DETAIL_PREFIX}（{now}）"),
        now,
    );

    // 总超时兜底：单个渠道各自有 8s 超时与重试，但 DNS 卡死这类问题不受它管。
    let report = match tokio::time::timeout(
        std::time::Duration::from_secs(TEST_TOTAL_TIMEOUT_SECS),
        st.notify.test_channels(&ev),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return Err(ApiError::new(
                axum::http::StatusCode::GATEWAY_TIMEOUT,
                codes::ALERT_TEST_TIMEOUT,
                format!("测试消息在 {TEST_TOTAL_TIMEOUT_SECS}s 内未完成"),
            ))
        }
    };

    let results: Vec<Value> = report
        .channels
        .iter()
        .filter(|c| match req.only.as_deref() {
            Some(only) => c.label == only,
            None => true,
        })
        .map(|c| {
            let (status, error) = match &c.error {
                None => (None, None),
                Some(e) => (channel_status_of(e), Some(e.to_string())),
            };
            json!({
                "label": c.label,
                "kind": c.kind.as_str(),
                "ok": c.ok(),
                "attempts": c.attempts,
                "status": status,
                "error": error,
                "code": c.error.as_ref().map(|e| e.code()),
            })
        })
        .collect();
    let ok = !results.is_empty()
        && results
            .iter()
            .all(|r| r.get("ok").and_then(Value::as_bool).unwrap_or(false));

    Ok(Json(json!({
        "ok": ok,
        "channels": results.len(),
        "results": results,
    })))
}

/// 从错误里取 HTTP 状态码（`Status` 变体才有）。
fn channel_status_of(e: &vigilrec_notify::ChannelError) -> Option<u16> {
    match e {
        vigilrec_notify::ChannelError::Status { status, .. } => Some(*status),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_message_is_recognisable() {
        // 正文必须一眼看出是测试消息，否则用户会当成真实磁盘告警去查盘。
        assert!(TEST_DETAIL_PREFIX.contains("测试"));
        // 必须覆盖 8s×3 次 + 退避（clippy 要求常量断言写成 const 块）。
        const { assert!(TEST_TOTAL_TIMEOUT_SECS >= 26) };
    }

    #[test]
    fn label_kind_is_parsed_from_prefix() {
        let mk = |label: &str| ChannelStatus {
            label: label.to_string(),
            kind: label.split('#').next().unwrap_or("generic").to_string(),
        };
        assert_eq!(mk("telegram#123456").kind, "telegram");
        assert_eq!(mk("bark#api.day.app").kind, "bark");
        // 无 `#` 的标签退回 generic，不能 panic。
        assert_eq!(mk("odd").kind, "odd");
    }

    #[test]
    fn status_error_exposes_http_code_only_for_status_variant() {
        let s = vigilrec_notify::ChannelError::Status {
            kind: "discord",
            status: 429,
        };
        assert_eq!(channel_status_of(&s), Some(429));
        let n = vigilrec_notify::ChannelError::Network {
            kind: "discord",
            detail: "timeout".into(),
        };
        assert_eq!(channel_status_of(&n), None);
    }
}
