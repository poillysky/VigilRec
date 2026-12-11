//! 代理降级与出口漂移 → 告警事件（PX-4 / PX-6 的事件侧）。
//!
//! 为什么放在 `notify` 而不是 `net`：依赖方向是 `notify → net`，反过来成环。
//! `net` 只负责「判定发生了什么」（[`vigilrec_net::ProxyDegradeEvent`]、
//! [`vigilrec_net::ExitDrift`]），翻译成人类可读、可推送、可去重的
//! [`Event`] 是分发层的事。
//!
//! 两类事件的区别：
//!
//! - **降级**（`proxy_degraded`）是「正在发生」的状态变化：代理挂了、走了
//!   直连兜底。它必须能推动作——运维看到就知道某个出口 IP 暴露了。
//! - **出口漂移**（`proxy_exit_mismatch`）是「质量信号」：IP 变了或地区不对，
//!   不一定立刻出事，但按平台风控的脾气通常意味着「再过几小时会被封」。
//!
//! 两者共用 `proxy_exit_mismatch` / `proxy_degraded` 两个告警键，与
//! [`vigilrec_config::errcode::alert_key`] 保持一致（`notify_on` 里写的就是
//! 这两个字符串）。

use vigilrec_config::errcode::alert_key;
use vigilrec_net::{AttemptFailure, ExitDrift, ProxyDegradeEvent, ProxyLeg, ProxyLegs};

use crate::event::{AlertKind, Event};

/// 把一次降级记录转成事件。
///
/// `detail` 里**只出现腿名、原因与下一步**——代理 URL 与凭据一律不进事件
/// （事件会进 SSE、通知中心、外部渠道，是全系统可见面最广的文本）。
pub fn degrade_event(rec: &ProxyDegradeEvent) -> Event {
    let mut detail = format!(
        "{} 腿代理不可用（{}），下一步：{}",
        rec.leg.as_str(),
        rec.reason.as_str(),
        step_label(&rec.step)
    );
    if let Some(hint) = hint_for(rec.reason) {
        detail.push('；');
        detail.push_str(hint);
    }
    Event::new(AlertKind::ProxyDegraded, detail, rec.ts)
}

/// 把一次出口漂移转成事件。
pub fn drift_event(drift: &ExitDrift, leg: ProxyLeg, ts: i64) -> Event {
    let detail = format!("{} 腿{}", leg.as_str(), drift.message());
    Event::new(AlertKind::ProxyExitMismatch, detail, ts)
}

/// 批量转换（供 app 层 drain 后一次性推送）。
pub fn degrade_events(recs: &[ProxyDegradeEvent]) -> Vec<Event> {
    recs.iter().map(degrade_event).collect()
}

/// 下一步的中文标签（`direct` / `backup` / `give_up` 对运维不直观）。
fn step_label(step: &str) -> &'static str {
    match step {
        "direct" => "直连兜底（真实 IP 已暴露）",
        "backup" => "切换备用代理",
        "give_up" => "放弃，该腿当前不可用",
        _ => "未知",
    }
}

/// 失败原因的中文处置建议（复用 `net` 的 hint，但只对可操作的原因给）。
fn hint_for(reason: AttemptFailure) -> Option<&'static str> {
    match reason {
        AttemptFailure::Config => Some("代理 URL 或认证字段格式不对"),
        AttemptFailure::Auth => Some("认证被拒，检查用户名与密码；不会降级以免掩盖配置错误"),
        AttemptFailure::Connect => Some("确认代理进程在运行且监听地址正确"),
        AttemptFailure::Dns => Some("域名解析失败（DoH 不可用或结果异常），换代理/直连都无法修复"),
        AttemptFailure::Timeout => Some("代理响应超时，可能被墙或带宽耗尽"),
    }
}

/// 判断一条降级是否需要**立即**告警（跳过去抖）。
///
/// `direct` 兜底必须立即告警：直连意味着真实 IP 已经暴露给平台，等 5 分钟
/// 去抖窗口过去再发，风控可能已经记上账了。`give_up` 更严重（该腿完全不可
/// 用），同样立即发。只有 `backup`（成功换到备用代理）可以走去抖。
pub fn is_urgent(rec: &ProxyDegradeEvent) -> bool {
    match rec.step.as_str() {
        // 直连兜底必须立即告警：真实 IP 已暴露给平台，风控可能已经记账。
        "direct" => true,
        // 放弃（该腿当前不可用）默认立即告警，但**链路层瞬时抖动**（connect/timeout）
        // 不升级：这类失败多半是同一次抖动、下一拍就自愈，一惊一乍地弹红警是误报。
        // 让它们走进编排循环的去抖窗口（同腿同原因 5 分钟只发一次、且只写流水不推通知）。
        // 真正的配置/认证错误仍是立即告警（那才是「代理没配好/密码错」，需要人干预）。
        "give_up" => !matches!(
            rec.reason,
            AttemptFailure::Connect | AttemptFailure::Timeout
        ),
        _ => false,
    }
}

/// 该腿的展示名（含是否配置了代理），用于事件标题去重。
///
/// **不带 URL**：`delivery_key` 是 `(kind, room)`，把 URL 拼进 room 会让
/// 「同一腿换了个代理」变成一条新告警，而去重表里堆满一次性键。
pub fn leg_label(leg: ProxyLeg, legs: &ProxyLegs) -> String {
    match legs.get(leg) {
        Some(_) => format!("{} 腿", leg.as_str()),
        None => format!("{} 腿（直连）", leg.as_str()),
    }
}

/// 告警键 → `AlertKind`（配置 `notify_on` 里的字符串反查）。
pub fn kind_for_key(key: &str) -> Option<AlertKind> {
    match key {
        alert_key::PROXY_DEGRADED => Some(AlertKind::ProxyDegraded),
        alert_key::PROXY_EXIT_MISMATCH => Some(AlertKind::ProxyExitMismatch),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rec(leg: ProxyLeg, reason: AttemptFailure, step: &str) -> ProxyDegradeEvent {
        ProxyDegradeEvent {
            leg,
            reason,
            step: step.to_string(),
            ts: 1_700_000_000_000,
        }
    }

    #[test]
    fn degrade_event_carries_leg_reason_and_step() {
        let e = degrade_event(&rec(ProxyLeg::Cdn, AttemptFailure::Timeout, "direct"));
        assert_eq!(e.kind, AlertKind::ProxyDegraded);
        assert!(e.detail.contains("cdn 腿"), "{}", e.detail);
        assert!(e.detail.contains("timeout"), "{}", e.detail);
        assert!(e.detail.contains("直连兜底"), "{}", e.detail);
        assert_eq!(e.i18n_key, "notify.proxy_degraded");
        assert_eq!(e.ts, 1_700_000_000_000);
    }

    /// 事件是全系统可见面最广的文本，绝不能带出代理 URL 或凭据。
    #[test]
    fn degrade_event_never_contains_credentials() {
        let mut r = rec(ProxyLeg::Api, AttemptFailure::Auth, "give_up");
        r.reason = AttemptFailure::Auth;
        let e = degrade_event(&r);
        assert!(!e.detail.contains("://"), "{}", e.detail);
        assert!(!e.detail.contains('@'), "{}", e.detail);
    }

    #[test]
    fn every_reason_has_a_hint() {
        for reason in [
            AttemptFailure::Config,
            AttemptFailure::Auth,
            AttemptFailure::Connect,
            AttemptFailure::Timeout,
        ] {
            assert!(hint_for(reason).is_some(), "{reason:?} 缺少处置建议");
        }
    }

    #[test]
    fn unknown_step_is_labelled_not_dropped() {
        let e = degrade_event(&rec(ProxyLeg::Browse, AttemptFailure::Connect, "weird"));
        assert!(e.detail.contains("未知"), "{}", e.detail);
    }

    /// 直连兜底与放弃必须立即告警；换备份可以走去抖。
    #[test]
    fn only_direct_and_give_up_are_urgent() {
        assert!(is_urgent(&rec(
            ProxyLeg::Cdn,
            AttemptFailure::Timeout,
            "direct"
        )));
        assert!(is_urgent(&rec(
            ProxyLeg::Cdn,
            AttemptFailure::Auth,
            "give_up"
        )));
        assert!(!is_urgent(&rec(
            ProxyLeg::Cdn,
            AttemptFailure::Connect,
            "backup"
        )));
    }

    #[test]
    fn drift_event_mentions_leg_and_region() {
        let d = ExitDrift::LocMismatch {
            expected: "JP".into(),
            actual: "US".into(),
        };
        let e = drift_event(&d, ProxyLeg::Api, 42);
        assert_eq!(e.kind, AlertKind::ProxyExitMismatch);
        assert!(e.detail.contains("api 腿"), "{}", e.detail);
        assert!(
            e.detail.contains("JP") && e.detail.contains("US"),
            "{}",
            e.detail
        );
    }

    #[test]
    fn drift_event_for_ip_change() {
        let d = ExitDrift::IpChanged {
            previous: "1.1.1.1".into(),
            current: "2.2.2.2".into(),
        };
        let e = drift_event(&d, ProxyLeg::Cdn, 1);
        assert!(
            e.detail.contains("1.1.1.1") && e.detail.contains("2.2.2.2"),
            "{}",
            e.detail
        );
    }

    #[test]
    fn batch_conversion_keeps_order() {
        let recs = vec![
            rec(ProxyLeg::Api, AttemptFailure::Timeout, "direct"),
            rec(ProxyLeg::Cdn, AttemptFailure::Connect, "backup"),
        ];
        let evs = degrade_events(&recs);
        assert_eq!(evs.len(), 2);
        assert!(evs[0].detail.contains("api 腿"));
        assert!(evs[1].detail.contains("cdn 腿"));
    }

    #[test]
    fn leg_label_marks_direct() {
        let legs = ProxyLegs {
            api: "socks5://h:1".into(),
            cdn: String::new(),
            browse: String::new(),
            upload: String::new(),
        };
        assert_eq!(leg_label(ProxyLeg::Api, &legs), "api 腿");
        assert_eq!(leg_label(ProxyLeg::Cdn, &legs), "cdn 腿（直连）");
    }

    /// 告警键反查必须与 `errcode::alert_key` 常量对得上，否则 `notify_on`
    /// 里写了键也匹配不到任何事件。
    #[test]
    fn alert_keys_round_trip_to_kinds() {
        assert_eq!(
            kind_for_key(alert_key::PROXY_DEGRADED),
            Some(AlertKind::ProxyDegraded)
        );
        assert_eq!(
            kind_for_key(alert_key::PROXY_EXIT_MISMATCH),
            Some(AlertKind::ProxyExitMismatch)
        );
        assert_eq!(kind_for_key("nope"), None);
    }
}
