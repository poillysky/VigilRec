//! 会话结束类别的**唯一**消费点：结束类别 → 生命周期动作。
//!
//! 类别（[`MediaEnd`]）由产生点当场给出（驱动/适配器/编排层各自的错误构造处），
//! 一路随 `vigilrec_contract::StreamEnd` 传到这里，**不存在「原始码 → 类别」的
//! 字符串表**：新增一个平台码时，编译器会强制该产生点表态，不会再出现「忘了
//! 登记就被兜底成真故障、把正常下播刷成房间错误」的老问题。
//!
//! ## 两条判定链共用它
//!
//! 1. **会话结束**（`run_room` 的 Err）：`StreamEnded` 必须重探一次平台，把结果
//!    作为 `still_live` 交给 [`decide`]。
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

use super::MediaEnd;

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

/// 类别 + 平台事实 → 动作。
///
/// `still_live`：会话以 [`MediaEnd::StreamEnded`] 结束后重探平台的结果
/// （`Some(true)` 在播 / `Some(false)` 已离线 / `None` 探测失败）。
/// 其他类别传 `None`，传了也不看。
pub(super) fn decide(kind: MediaEnd, still_live: Option<bool>) -> Action {
    match kind {
        MediaEnd::NoPublisher => Action::EmptyChannel,
        MediaEnd::StreamEnded => match still_live {
            Some(true) => Action::LiveNoMedia,
            // 平台也离线，或重探失败：按离线收尾。下播是常态，探测失败先当离线，
            // 下一轮调度探测会把真故障重新暴露出来。
            Some(false) | None => Action::Offline,
        },
        // 已经是「媒体没流 + 平台仍报在播」的合成结论，动作固定。
        MediaEnd::LiveNoMedia => Action::LiveNoMedia,
        MediaEnd::AuthExpired => Action::AuthPaused,
        MediaEnd::Transient => Action::Retry,
        MediaEnd::Fatal => Action::Fail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 下播（平台也离线 / 探测失败）→ 正常收尾；平台仍说在播 → 按「无流」计数。
    #[test]
    fn stream_ended_requires_platform_confirmation() {
        assert_eq!(decide(MediaEnd::StreamEnded, Some(false)), Action::Offline);
        assert_eq!(decide(MediaEnd::StreamEnded, None), Action::Offline);
        assert_eq!(
            decide(MediaEnd::StreamEnded, Some(true)),
            Action::LiveNoMedia
        );
    }

    #[test]
    fn other_kinds_map_to_single_actions() {
        assert_eq!(decide(MediaEnd::NoPublisher, None), Action::EmptyChannel);
        assert_eq!(decide(MediaEnd::AuthExpired, None), Action::AuthPaused);
        assert_eq!(decide(MediaEnd::Transient, None), Action::Retry);
        assert_eq!(decide(MediaEnd::Fatal, None), Action::Fail);
        // 任务层（`start`）拿到的是已合成好的类别，必须仍走「无流」计数分支，
        // 不能退化成一次性真故障（否则丢掉 streak 与 5 分钟冷却）。
        assert_eq!(decide(MediaEnd::LiveNoMedia, None), Action::LiveNoMedia);
    }
}
