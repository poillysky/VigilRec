//! 媒体层会话结束的**类型化**形状（取代裸 `(code, message)`）。
//!
//! ## 为什么类别要跟着错误一起走
//!
//! 旧写法里错误只是一个 `(String, String)`：驱动/适配器只报原始码，编排层再用
//! 一张「码 → 类别」的字符串表反查「这算不算主播下线」。那张表是纯字符串
//! `match`，编译器看不见：新增一个平台码忘了登记，就会被兜底成真故障，把正常
//! 下播刷成面板红字。
//!
//! 现在**判定用的三要素**由**产生点**当场给出，一路随 [`StreamEnd`] 传到消费者，
//! 不需要、也不允许再查表：
//!
//! | 要素 | 字段 | 消费者 |
//! |---|---|---|
//! | 会话结束类别 | [`MediaEnd`]（`kind`） | `engine/lifecycle::decide` |
//! | 架构层 + 是否可重试 | [`Layer`]（`layer`） / `retryable` | `Engine::record_layer_failure` 的日志与 `/metrics` |
//! | 调度恢复策略 | [`Recovery`]（`recovery`） | `orchestrator::classify_start_error` |
//!
//! - 产生点最清楚「这是下播、鉴权、抖动还是真故障」「这是哪一层的错」，赋值即自证；
//! - 编译器强制每个产生点都必须表态（少给一个层就编译不过）；
//! - 原始码与消息原样保留，面板/事件/指标/测试断言的文案与口径不变。
//!
//! 为避免每个产生点写一堆字段，按层给了便捷构造 [`StreamEnd::sources`] /
//! [`StreamEnd::protocol`] / … —— **仍然要求调用方显式选层**，只是把「其余字段
//! 的合理缺省」收敛到一处；特例用 [`StreamEnd::with_recovery`] /
//! [`StreamEnd::with_retryable`] / [`StreamEnd::with_metric_code`] 覆盖。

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

/// 架构分层（`docs/架构改造-分层解耦与故障隔离.md` §3.1 / §4.6）。
///
/// 错误、指标、日志都带这个维度：一旦故障发生，必须能直接回答「是哪一层
/// 出的问题」，而不是从一行中文里猜。层名是稳定契约，不许改名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// L1 接入适配：探测、签名、解析播放信息、平台私有密钥还原。
    L1Sources,
    /// L2 协议取流：HLS/DASH/FLV/RTMP/Agora 与安全切点。
    L2Protocol,
    /// L3a 热落盘：命名、Writer、part 台账、封口。
    L3aStorage,
    /// L3b 冷归档：分组、合并、校验、转移、清理。
    L3bArchive,
    /// L4 后处理：元数据、封面、上传、通知、重试。
    L4Post,
    /// L5 控制面：配置快照、调度、平台分桶、熔断、观测。
    L5Control,
    /// Infra 共享内核：网络、状态库、媒体、通知通道。
    Infra,
}

impl Layer {
    /// 稳定字符串（日志 / 事件 / 指标标签）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::L1Sources => "l1_sources",
            Self::L2Protocol => "l2_protocol",
            Self::L3aStorage => "l3a_storage",
            Self::L3bArchive => "l3b_archive",
            Self::L4Post => "l4_post",
            Self::L5Control => "l5_control",
            Self::Infra => "infra",
        }
    }

    /// 全部层（测试 / 文档自检遍历用）。
    pub fn all() -> &'static [Layer] {
        &[
            Layer::L1Sources,
            Layer::L2Protocol,
            Layer::L3aStorage,
            Layer::L3bArchive,
            Layer::L4Post,
            Layer::L5Control,
            Layer::Infra,
        ]
    }
}

/// 调度恢复策略（`orchestrator` 的 `ErrPolicy` 由它一对一映射而来）。
///
/// 与 [`MediaEnd`] 分开是必要的：同一个类别在不同产生点可以有不同恢复策略
/// （例：「探测失败」与「磁盘满」都是 `Fatal`，前者退避重试、后者长暂停），
/// 只有产生点知道该退多快。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// 退避后按 `ERROR_RETRY_MS` 重试（网络抖动、上游瞬时错误）。
    Retry,
    /// 限流：按上游 `retry_after`（秒）精确退避；`0` 表示上游没给，用默认间隔。
    RetryAfter(u64),
    /// 凭据失效：长暂停后自动重探（`PAUSE_COOKIE_MS`），不永久停。
    PauseAuth,
    /// 确定性故障：长暂停后自动重探（`PAUSE_PERMANENT_MS`），不空转。
    PausePermanent,
    /// 本场停止（解密材料损坏等，重试无意义）。
    Stop,
}

/// 一次录制会话的结束（类别 + 层 + 原始码 + 消息 + 恢复策略）。
///
/// `code` 是稳定标识（面板/事件用它），`message` 只给人看，
/// `metric_code` 是指标标签用的稳定码（多数情况等于 `code`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEnd {
    /// 结束类别（由产生点给出，`engine/lifecycle::decide` 直接消费）。
    pub kind: MediaEnd,
    /// 出错的架构层（由产生点给出，日志与 `/metrics` 的 `layer` 标签）。
    pub layer: Layer,
    /// 原始码（保持各驱动/平台历史的字符串口径不变）。
    pub code: String,
    /// 可读消息（脱敏后）。
    pub message: String,
    /// 调度恢复策略（`orchestrator` 直接消费，不再按码反查）。
    pub recovery: Recovery,
    /// 是否值得稍后重试（`/metrics` 的 `retryable` 标签）。
    pub retryable: bool,
    /// 指标标签用的稳定码。
    ///
    /// 多数情况等于 [`Self::code`]；少数「分组码」在这里粗化以控基数
    /// （`agora.ap_*` → `agora_ap`、`agora.no_media_live` → `no_media_live`、
    /// 控制面 `config_missing`、兜底 `unclassified`）。**对外口径与旧实现逐字一致**。
    pub metric_code: String,
}

impl StreamEnd {
    /// 按层构造的共同实现（私有：外部必须显式选层）。
    fn of(
        layer: Layer,
        kind: MediaEnd,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let code = code.into();
        Self {
            kind,
            layer,
            recovery: Self::default_recovery(kind),
            retryable: true,
            metric_code: code.clone(),
            code,
            message: message.into(),
        }
    }

    /// 类别 → 缺省恢复策略。
    ///
    /// `AuthExpired` 是唯一「不能靠退避自愈、但也不该本场停」的类别（要人换
    /// Cookie），其余（**含 `Fatal`**）一律先退避重试——`Fatal` 的「长期暂停」
    /// 由产生点用 [`Self::with_recovery`] 显式给出，不在这里一刀切。
    fn default_recovery(kind: MediaEnd) -> Recovery {
        match kind {
            MediaEnd::AuthExpired => Recovery::PauseAuth,
            _ => Recovery::Retry,
        }
    }

    /// L1 接入适配（探测 / 签名 / 解析播放信息 / 平台私有密钥）。
    pub fn sources(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L1Sources, kind, code, message)
    }

    /// L2 协议取流（HLS/DASH/FLV/RTMP/Agora 与安全切点）。
    pub fn protocol(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L2Protocol, kind, code, message)
    }

    /// L3a 热落盘（命名 / Writer / part 台账 / 封口）。
    pub fn storage(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L3aStorage, kind, code, message)
    }

    /// L3b 冷归档（分组 / 合并 / 校验 / 转移 / 清理）。
    pub fn archive(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L3bArchive, kind, code, message)
    }

    /// L4 后处理（元数据 / 封面 / 上传 / 通知 / 重试）。
    pub fn post(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L4Post, kind, code, message)
    }

    /// L5 控制面（配置快照 / 调度 / 平台分桶 / 熔断 / 观测）。
    pub fn control(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::L5Control, kind, code, message)
    }

    /// Infra 兜底：产生点说不清归属层的错误（也含各驱动自造的平台私有码）。
    ///
    /// 语义固定为「不可重试 + 指标标签 `unclassified`」：这是旧「码 → 层」表
    /// 兜底分支的**逐字口径**（`_ => (Layer::Infra, "unclassified", false)`），
    /// 保留它才能让既有面板/告警规则在升级后看到同一串标签值。
    pub fn infra(kind: MediaEnd, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::of(Layer::Infra, kind, code, message)
            .with_metric_code("unclassified")
            .with_retryable(false)
    }

    /// 覆盖恢复策略（产生点知道这一条该退多快）。
    #[must_use]
    pub fn with_recovery(mut self, recovery: Recovery) -> Self {
        self.recovery = recovery;
        self
    }

    /// 覆盖可重试标记（决定 `/metrics` 的 `retryable` 标签）。
    #[must_use]
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// 覆盖指标标签码（`code` 的粗化口径，见 [`Self::metric_code`]）。
    #[must_use]
    pub fn with_metric_code(mut self, metric_code: impl Into<String>) -> Self {
        self.metric_code = metric_code.into();
        self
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
    fn constructor_keeps_code_and_message_verbatim() {
        let e = StreamEnd::protocol(MediaEnd::StreamEnded, "stream_ended", "主播已下播");
        assert_eq!(e.kind, MediaEnd::StreamEnded);
        assert_eq!(e.layer, Layer::L2Protocol);
        assert_eq!(e.code, "stream_ended");
        assert_eq!(e.message, "主播已下播");
        // 指标标签默认等于原始码，恢复策略默认「退避重试」，默认可重试。
        assert_eq!(e.metric_code, "stream_ended");
        assert_eq!(e.recovery, Recovery::Retry);
        assert!(e.retryable);
    }

    #[test]
    fn display_shows_only_message() {
        let e = StreamEnd::storage(MediaEnd::Fatal, "io_failed", "创建目录失败");
        assert_eq!(e.to_string(), "创建目录失败");
        assert_eq!(format!("收尾：{e}"), "收尾：创建目录失败");
    }

    #[test]
    fn auth_expired_defaults_to_pause_auth() {
        // 鉴权失效不需要调用方再写一遍恢复策略：类别本身就意味着「等人换凭据」。
        let e = StreamEnd::sources(MediaEnd::AuthExpired, "AUTH_EXPIRED", "Cookie 失效");
        assert_eq!(e.recovery, Recovery::PauseAuth);
    }

    #[test]
    fn fallback_recovery_is_retry_even_for_fatal() {
        // 对齐旧 `classify_start_error` 的 `_ => Retry` 兜底：未知码 + Fatal
        // 也只能退避重试，绝不能凭空变成「长暂停/停止」。
        let e = StreamEnd::infra(MediaEnd::Fatal, "something-new", "未知");
        assert_eq!(e.recovery, Recovery::Retry);
        assert_eq!(e.layer, Layer::Infra);
        assert_eq!(e.metric_code, "unclassified");
        assert!(!e.retryable);
    }

    #[test]
    fn builders_override_defaults() {
        let e = StreamEnd::storage(MediaEnd::Fatal, "io_failed", "写盘失败")
            .with_recovery(Recovery::PausePermanent)
            .with_retryable(false)
            .with_metric_code("io_failed_group");
        assert_eq!(e.recovery, Recovery::PausePermanent);
        assert!(!e.retryable);
        assert_eq!(e.metric_code, "io_failed_group");
        // 原始码不受指标标签覆盖影响（面板/事件仍用原始码）。
        assert_eq!(e.code, "io_failed");
    }

    #[test]
    fn layer_names_are_stable() {
        for layer in Layer::all() {
            assert!(!layer.as_str().is_empty());
        }
        assert_eq!(Layer::all().len(), 7);
        assert_eq!(Layer::L1Sources.as_str(), "l1_sources");
        assert_eq!(Layer::L2Protocol.as_str(), "l2_protocol");
        assert_eq!(Layer::L3aStorage.as_str(), "l3a_storage");
        assert_eq!(Layer::L3bArchive.as_str(), "l3b_archive");
        assert_eq!(Layer::L4Post.as_str(), "l4_post");
        assert_eq!(Layer::L5Control.as_str(), "l5_control");
        assert_eq!(Layer::Infra.as_str(), "infra");
    }

    #[test]
    fn every_layer_has_a_constructor() {
        // 层与构造器必须一一对应：漏一个就说明有产生点被迫用兜底 `infra()`。
        for kind in [MediaEnd::Fatal, MediaEnd::Transient] {
            for (layer, e) in [
                (Layer::L1Sources, StreamEnd::sources(kind, "x", "x")),
                (Layer::L2Protocol, StreamEnd::protocol(kind, "x", "x")),
                (Layer::L3aStorage, StreamEnd::storage(kind, "x", "x")),
                (Layer::L3bArchive, StreamEnd::archive(kind, "x", "x")),
                (Layer::L4Post, StreamEnd::post(kind, "x", "x")),
                (Layer::L5Control, StreamEnd::control(kind, "x", "x")),
                (Layer::Infra, StreamEnd::infra(kind, "x", "x")),
            ] {
                assert_eq!(e.layer, layer);
            }
        }
    }
}
