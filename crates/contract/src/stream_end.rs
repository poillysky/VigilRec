//! 媒体层会话结束的**类型化**形状（取代裸 `(code, message)`）。
//!
//! ## 为什么类别要跟着错误一起走
//!
//! 旧写法里错误只是一个 `(String, String)`：驱动/适配器只报原始码，编排层再用
//! 一张「码 → 类别」的字符串表反查「这算不算主播下线」。那张表是纯字符串
//! `match`，编译器看不见：新增一个平台码忘了登记，就会被兜底成真故障，把正常
//! 下播刷成面板红字。
//!
//! 现在类别（[`MediaEnd`]）由**产生点**当场给出，一路随 [`StreamEnd`] 传到
//! `engine/lifecycle::decide`，不需要、也不允许再查表：
//!
//! - 产生点最清楚「这是下播、鉴权、抖动还是真故障」，赋值即自证；
//! - 编译器强制每个产生点都必须表态（少给一个类别就编译不过）；
//! - 原始码与消息原样保留，面板/事件/指标/测试断言的文案与口径不变。

/// 媒体层会话结束类别（唯一来源，不再用字符串反查）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaEnd {
    /// 频道里连发布者都没有（Agora）：主播没开播/刚下播，属正常。
    NoPublisher,
    /// 媒体层没有流了：主播下播、CDN 撤流、连续重连无数据。
    StreamEnded,
    /// 媒体层没流了，但**重探确认平台仍报在播**：按「在线取不到流」计数处理。
    ///
    /// 与 [`Self::StreamEnded`] 分开是必要的：前者是「媒体事实」，后者是
    /// 「媒体事实 + 平台事实」的合成结论，生命周期动作完全不同（正常收尾 vs
    /// 首场告警 + 冷却）。
    LiveNoMedia,
    /// 鉴权失效（Cookie/Token 过期）：平台不会自愈，需人介入。
    AuthExpired,
    /// 瞬时故障：网络抖动 / 上游偶发 / AP 临时不给节点，退避可自愈。
    Transient,
    /// 确定性故障：解码/落盘/协议不支持等，退避无用。
    Fatal,
}

/// 一次录制会话的结束（类别 + 原始码 + 人话消息）。
///
/// `code` 是稳定标识（面板/事件/指标标签用它），`message` 只给人看。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEnd {
    /// 结束类别（由产生点给出，`engine/lifecycle::decide` 直接消费）。
    pub kind: MediaEnd,
    /// 原始码（保持各驱动/平台历史的字符串口径不变）。
    pub code: String,
    /// 可读消息（脱敏后）。
    pub message: String,
}

impl StreamEnd {
    /// 新建：类别必须显式给出，避免「忘记分类就默认成真故障」的老毛病。
    pub fn new(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind,
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for StreamEnd {
    /// 只显示人话消息：调用方原有的 `format!("…{err}")` 文案保持不变。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keeps_code_and_message_verbatim() {
        let e = StreamEnd::new(MediaEnd::StreamEnded, "stream_ended", "主播已下播");
        assert_eq!(e.kind, MediaEnd::StreamEnded);
        assert_eq!(e.code, "stream_ended");
        assert_eq!(e.message, "主播已下播");
    }

    #[test]
    fn display_shows_only_message() {
        let e = StreamEnd::new(MediaEnd::Fatal, "io_failed", "创建目录失败");
        assert_eq!(e.to_string(), "创建目录失败");
        assert_eq!(format!("收尾：{e}"), "收尾：创建目录失败");
    }
}
