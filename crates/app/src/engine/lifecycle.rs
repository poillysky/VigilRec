//! 会话结束的**唯一**识别表：原始错误码 → 结束类别 → 生命周期动作。
//!
//! 适配器和取流驱动只报原始码（`flv_http_error` / `agora.no_frame` / ...），
//! 一律不自己判断「这算不算主播下线」；判断只发生在这里。之前这些列表散在
//! `run_room`（`is_no_media_end` 白名单）和 `start`（三串 `matches!`）两处，
//! 新增一个平台码就要改两处，漏一处就把正常下播刷成「房间错误」。
//!
//! ## 两条判定链共用它
//!
//! 1. **会话结束**（`run_room` 的 Err）：先 [`end_kind`] 归类；`StreamEnded`
//!    必须重探一次平台，把结果作为 `still_live` 交给 [`decide`]。
//! 2. **任务收尾**（`start` 的 Err）：按 [`decide`] 的动作做计数/告警/暂停。
//!
//! ## 网络波动怎么处理
//!
//! - 抖动/上游偶发（`Transient`）→ 只退避 + WARN，**不写面板红字**；
//! - 鉴权失效（`AuthExpired`）→ 连续 `AUTH_FAIL_PAUSE_STREAK` 次才暂停自动重试；
//! - 平台说在播却拿不到流（`LiveNoMedia`）→ 首场告警，之后只留 WARN 与快照；
//! - 媒体层明确没流（`StreamEnded`）且平台也离线 → 正常收尾，不进错误通道；
//! - 探测自身失败 → 按离线处理（宁可漏报一次真故障，也不误报正常下播）。
//!
//! 平台侧「上线/离线」的归一判定不在这里：适配器给事实、`Probe::resolved()`
//! 叠加标志、`orchestrator` 连续确认（[docs/04 §3/§4]）。
//!
//! [docs/04 §3/§4]: ../../../../docs/04-平台适配与直播状态判定规范.md

use vigilrec_config::errcode::ErrCode;

/// 会话结束类别（只由 [`end_kind`] 产出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndKind {
    /// 频道里连发布者都没有（Agora）：主播没开播/刚下播，属正常。
    NoPublisher,
    /// 媒体层没有流了：主播下播、CDN 撤流、连续重连无数据。
    StreamEnded,
    /// 鉴权失效（Cookie/Token 过期）：平台不会自愈，需人介入。
    AuthExpired,
    /// 瞬时故障：网络抖动 / 上游偶发 / AP 临时不给节点，退避可自愈。
    Transient,
    /// 确定性故障：解码/落盘/协议不支持等，退避无用。
    Fatal,
}

/// 生命周期动作（只由 [`decide`] 产出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    /// 正常离线：记 `room.offline`、清错误、已落盘素材照常归档。
    Offline,
    /// 空频道：离线 + 按次数指数冷却（不报错）。
    EmptyChannel,
    /// 软失败：不写面板错误，退避重试。
    Retry,
    /// 鉴权失效：按连续次数告警并暂停自动重试。
    AuthPaused,
    /// 平台说在播但拿不到流：按 streak 只报一次。
    LiveNoMedia,
    /// 真故障：写面板错误 + `PermanentError` 告警。
    Fail,
}

/// 原始错误码 → 结束类别。**新增平台码只改这一张表。**
pub(super) fn end_kind(code: &str) -> EndKind {
    match code {
        // 空频道：平台列表可能滞后报在线，但频道里没人推流。
        "agora.no_publisher" => EndKind::NoPublisher,
        // 媒体层没流了：统一结束码 + 各驱动「无帧/空流/原生断开」的历史码。
        "stream_ended" | "offline" | "native_dead" | "agora.no_frame" | "agora.empty" => {
            EndKind::StreamEnded
        }
        // 鉴权失效：平台不会自愈。
        c if c == ErrCode::AuthExpired.as_str() => EndKind::AuthExpired,
        // 瞬时故障：退避几次通常就好，不该让用户看到红字。
        "upstream" | "network" | "probe_failed" | "agora.ap_unreachable"
        | "agora.ap_empty_body" | "agora.ap_bad_json" | "agora.no_edge" | "agora.join_timeout"
        | "agora.ws" | "agora.read_timeout" | "agora.rejoin" | "agora.join_rejected"
        // FC2 死 token：起录撞并发 control WS 的陪跑死 token，子清单/分片全 403、
        // 0 字节收尾；退避后再起录通常即拿到活 token，属自愈型瞬时错误。
        | "fc2.dead_token" => EndKind::Transient,
        // 其余（解码失败、落盘失败、协议不支持、未知码）一律真故障。
        _ => EndKind::Fatal,
    }
}

/// 类别 + 平台事实 → 动作。
///
/// `still_live`：会话以 [`EndKind::StreamEnded`] 结束后重探平台的结果
/// （`Some(true)` 在播 / `Some(false)` 已离线 / `None` 探测失败）。
/// 其他类别传 `None`，传了也不看。
pub(super) fn decide(kind: EndKind, still_live: Option<bool>) -> Action {
    match kind {
        EndKind::NoPublisher => Action::EmptyChannel,
        EndKind::StreamEnded => match still_live {
            Some(true) => Action::LiveNoMedia,
            // 平台也离线，或重探失败：按离线收尾。下播是常态，探测失败先当离线，
            // 下一轮调度探测会把真故障重新暴露出来。
            Some(false) | None => Action::Offline,
        },
        EndKind::AuthExpired => Action::AuthPaused,
        EndKind::Transient => Action::Retry,
        EndKind::Fatal => Action::Fail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_end_codes_are_classified() {
        for c in [
            "stream_ended",
            "offline",
            "native_dead",
            "agora.no_frame",
            "agora.empty",
        ] {
            assert_eq!(end_kind(c), EndKind::StreamEnded, "{c}");
        }
        assert_eq!(end_kind("agora.no_publisher"), EndKind::NoPublisher);
        assert_eq!(
            end_kind(ErrCode::AuthExpired.as_str()),
            EndKind::AuthExpired
        );
    }

    #[test]
    fn transient_codes_do_not_become_fatal() {
        for c in [
            "upstream",
            "network",
            "probe_failed",
            "agora.ap_unreachable",
            "agora.ap_empty_body",
            "agora.ap_bad_json",
            "agora.no_edge",
            "agora.join_timeout",
            "agora.ws",
            "agora.read_timeout",
            "agora.rejoin",
            "agora.join_rejected",
            "fc2.dead_token",
        ] {
            assert_eq!(end_kind(c), EndKind::Transient, "{c}");
        }
    }

    #[test]
    fn unknown_codes_stay_fatal() {
        assert_eq!(end_kind("flv_http_error"), EndKind::Fatal);
        assert_eq!(end_kind("decrypt_failed"), EndKind::Fatal);
        assert_eq!(end_kind("whatever_new_code"), EndKind::Fatal);
    }

    /// 下播（平台也离线 / 探测失败）→ 正常收尾；平台仍说在播 → 按「无流」计数。
    #[test]
    fn stream_ended_requires_platform_confirmation() {
        assert_eq!(decide(EndKind::StreamEnded, Some(false)), Action::Offline);
        assert_eq!(decide(EndKind::StreamEnded, None), Action::Offline);
        assert_eq!(
            decide(EndKind::StreamEnded, Some(true)),
            Action::LiveNoMedia
        );
    }

    #[test]
    fn other_kinds_map_to_single_actions() {
        assert_eq!(decide(EndKind::NoPublisher, None), Action::EmptyChannel);
        assert_eq!(decide(EndKind::AuthExpired, None), Action::AuthPaused);
        assert_eq!(decide(EndKind::Transient, None), Action::Retry);
        assert_eq!(decide(EndKind::Fatal, None), Action::Fail);
    }
}
