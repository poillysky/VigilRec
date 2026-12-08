//! 统一错误码表（对齐 `docs/3-专题/19-附录.md` §15.2、`02§3.3`、`21§6`）。
//!
//! 为什么错误码要集中在一个 enum，而不是各层各写字符串：
//!
//! - **重试策略是全局决策，不是局部实现细节**。同一件事（429）在探测层、
//!   分片下载层、后处理层都必须被判成「可重试」，靠三处各自 `if status == 429`
//!   迟早漂移成三种口径——最难查的线上故障就是「某一层默默不重试」。
//! - **告警键要稳定**。`disk_low` / `cookie_invalid` / `permanent_error` 这些
//!   键被写进 Grafana 规则与通知渠道过滤，改一个字母等于静默丢掉一条告警。
//! - **前端要显示可行动的中文**。错误码是稳定标识，文案随语言变，
//!   两者必须分开（码进事件/日志，文案在前端按 `message_key` 查表）。
//!
//! 三档分类（§15.2）：
//! - `Retryable`：等一会儿再试有意义的（超时、429、分片坏）。
//! - `Permanent`：同一输入再试一万次也一样（403 封禁、非媒体内容）。
//! - `Fatal`：连身份都不成立了（token 失效），必须先刷新再试**一次**。
//!
//! 另有第四档 `Normal`：`STREAM_ENDED` 不是错误，是「这场播完了」，
//! 把它混进 `Retryable` 会让正常下播触发退避重连、把一场直播录成十几段。

/// 统一错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ErrCode {
    /// 请求超时。
    NetTimeout,
    /// 403/418：按平台可能可重试（有的平台风控会自己解除）。
    NetForbidden,
    /// 429：限流，退避后重试。
    NetRateLimit,
    /// 分片非法（非媒体内容、长度不符）。
    SegInvalid,
    /// Token 失效：刷新一次后可重试，再失败即 Fatal。
    AuthExpired,
    /// 连续空轮：正常结束，不是错误。
    StreamEnded,
    /// 连续 Pending：CDN 侧不可用，退避重建。
    CdnDown,
}

impl ErrCode {
    /// 线上稳定字符串（进日志 / 事件 / Prometheus 标签 / 告警规则）。
    ///
    /// 这些字面量是**对外契约**，不许改。
    pub fn as_str(self) -> &'static str {
        match self {
            ErrCode::NetTimeout => "NET_TIMEOUT",
            ErrCode::NetForbidden => "NET_FORBIDDEN",
            ErrCode::NetRateLimit => "NET_RATE_LIMIT",
            ErrCode::SegInvalid => "SEG_INVALID",
            ErrCode::AuthExpired => "AUTH_EXPIRED",
            ErrCode::StreamEnded => "STREAM_ENDED",
            ErrCode::CdnDown => "CDN_DOWN",
        }
    }

    /// 小写下划线的告警键（Prometheus `alert_key` / 通知过滤维度）。
    ///
    /// 与 [`Self::as_str`] 分开：错误码是给日志与人看的全大写标识，
    /// 告警键要能和 `disk_low` / `cookie_invalid` 这类既有键排在一起。
    pub fn alert_key(self) -> &'static str {
        match self {
            ErrCode::NetTimeout => "net_timeout",
            ErrCode::NetForbidden => "net_forbidden",
            ErrCode::NetRateLimit => "net_rate_limit",
            ErrCode::SegInvalid => "seg_invalid",
            ErrCode::AuthExpired => "cookie_invalid",
            ErrCode::StreamEnded => "stream_ended",
            ErrCode::CdnDown => "cdn_down",
        }
    }

    /// 默认分类（`NET_FORBIDDEN` 的平台差异由 [`Self::class_for_platform`] 处理）。
    pub fn class(self) -> ErrorClass {
        match self {
            ErrCode::NetTimeout | ErrCode::NetRateLimit | ErrCode::SegInvalid => {
                ErrorClass::Retryable
            }
            // 默认按 Permanent：多数平台的 403 是封禁/地区限制，重试只会加重风控。
            // 少数平台（风控会自动解除）在 profile 里显式声明可重试。
            ErrCode::NetForbidden => ErrorClass::Permanent,
            ErrCode::AuthExpired => ErrorClass::Fatal,
            ErrCode::CdnDown => ErrorClass::Retryable,
            ErrCode::StreamEnded => ErrorClass::Normal,
        }
    }

    /// 结合平台特性判定分类。
    ///
    /// `forbidden_is_retryable` 来自域 Profile / 平台配置：某些平台的风控是
    /// 限时冷却（等 10 分钟自己好），另一些是长期封禁。把这条差异写进配置
    /// 而不是散落在 adapter 里，才符合红线 ⑧「平台策略必须横切统一」。
    pub fn class_for_platform(self, forbidden_is_retryable: bool) -> ErrorClass {
        match self {
            ErrCode::NetForbidden if forbidden_is_retryable => ErrorClass::Retryable,
            other => other.class(),
        }
    }

    /// 是否值得再试一次。
    pub fn is_retryable(self) -> bool {
        self.class().is_retryable()
    }

    /// 是否需要先刷新凭据再重试（且只刷新一次）。
    pub fn needs_credential_refresh(self) -> bool {
        matches!(self, ErrCode::AuthExpired)
    }

    /// 是否应当停止本场录制（`Normal` 与 `Fatal` 都停，但语义不同）。
    pub fn stops_recording(self) -> bool {
        matches!(self.class(), ErrorClass::Normal | ErrorClass::Fatal)
    }

    /// 由 HTTP 状态码归类。`None` 表示「不是可归类的状态码」。
    ///
    /// 404 刻意**不**映射成错误码：分片 404 在 HLS 里通常是「还没生成」，
    /// 由分片层按自己的重试节奏处理，归成 `CdnDown` 会让整场录制退避重建。
    pub fn from_http_status(status: u16) -> Option<Self> {
        match status {
            403 | 418 => Some(ErrCode::NetForbidden),
            429 => Some(ErrCode::NetRateLimit),
            401 => Some(ErrCode::AuthExpired),
            _ => None,
        }
    }

    /// 全部错误码（前端/文档/测试遍历用）。
    pub fn all() -> &'static [ErrCode] {
        &[
            ErrCode::NetTimeout,
            ErrCode::NetForbidden,
            ErrCode::NetRateLimit,
            ErrCode::SegInvalid,
            ErrCode::AuthExpired,
            ErrCode::StreamEnded,
            ErrCode::CdnDown,
        ]
    }
}

/// 三档分类 + `Normal`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ErrorClass {
    /// 等一会儿再试有意义。
    Retryable,
    /// 同一输入再试也一样。
    Permanent,
    /// 身份不成立，必须先刷新再试一次。
    Fatal,
    /// 正常结束（下播），不是错误。
    Normal,
}

impl ErrorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorClass::Retryable => "retryable",
            ErrorClass::Permanent => "permanent",
            ErrorClass::Fatal => "fatal",
            ErrorClass::Normal => "normal",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(self, ErrorClass::Retryable)
    }

    /// 是否该计入 `permanent_error` 告警（`Normal` 与 `Retryable` 都不算）。
    pub fn is_alert(self) -> bool {
        matches!(self, ErrorClass::Permanent | ErrorClass::Fatal)
    }

    pub fn all() -> &'static [ErrorClass] {
        &[
            ErrorClass::Retryable,
            ErrorClass::Permanent,
            ErrorClass::Fatal,
            ErrorClass::Normal,
        ]
    }
}

/// 告警键常量（与 `17§13.5` / `21§4.2` 的规则名一一对应）。
///
/// 用常量而不是散落字面量：Grafana 规则按这些键过滤，写错一个字母就是
/// 「规则永远不触发」，而且不会有人发现。
pub mod alert_key {
    pub const DISK_LOW: &str = "disk_low";
    pub const DISK_OK: &str = "disk_ok";
    pub const DISK_ERROR: &str = "disk_error";
    pub const COOKIE_INVALID: &str = "cookie_invalid";
    pub const DECRYPT_FAILED: &str = "decrypt_failed";
    pub const PERMANENT_ERROR: &str = "permanent_error";
    pub const PROXY_DEGRADED: &str = "proxy_degraded";
    pub const PROXY_EXIT_MISMATCH: &str = "proxy_exit_mismatch";
    pub const RECORDING_GAPS_GROWING: &str = "recording_gaps_growing";
    pub const FFMPEG_FALLBACK_SPIKE: &str = "ffmpeg_fallback_spike";

    /// 全部告警键（测试与 `/metrics` 自检用）。
    pub const ALL: &[&str] = &[
        DISK_LOW,
        DISK_OK,
        DISK_ERROR,
        COOKIE_INVALID,
        DECRYPT_FAILED,
        PERMANENT_ERROR,
        PROXY_DEGRADED,
        PROXY_EXIT_MISMATCH,
        RECORDING_GAPS_GROWING,
        FFMPEG_FALLBACK_SPIKE,
    ];
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_appendix_15_2() {
        // 逐条对齐 `docs/3-专题/19-附录.md` §15.2 的表。
        assert_eq!(ErrCode::NetTimeout.as_str(), "NET_TIMEOUT");
        assert_eq!(ErrCode::NetForbidden.as_str(), "NET_FORBIDDEN");
        assert_eq!(ErrCode::NetRateLimit.as_str(), "NET_RATE_LIMIT");
        assert_eq!(ErrCode::SegInvalid.as_str(), "SEG_INVALID");
        assert_eq!(ErrCode::AuthExpired.as_str(), "AUTH_EXPIRED");
        assert_eq!(ErrCode::StreamEnded.as_str(), "STREAM_ENDED");
        assert_eq!(ErrCode::CdnDown.as_str(), "CDN_DOWN");
    }

    #[test]
    fn default_classes_match_appendix() {
        assert_eq!(ErrCode::NetTimeout.class(), ErrorClass::Retryable);
        assert_eq!(ErrCode::NetForbidden.class(), ErrorClass::Permanent);
        assert_eq!(ErrCode::NetRateLimit.class(), ErrorClass::Retryable);
        assert_eq!(ErrCode::SegInvalid.class(), ErrorClass::Retryable);
        assert_eq!(ErrCode::AuthExpired.class(), ErrorClass::Fatal);
        assert_eq!(ErrCode::StreamEnded.class(), ErrorClass::Normal);
        assert_eq!(ErrCode::CdnDown.class(), ErrorClass::Retryable);
    }

    #[test]
    fn forbidden_can_be_retryable_per_platform() {
        assert!(ErrCode::NetForbidden
            .class_for_platform(true)
            .is_retryable());
        assert_eq!(
            ErrCode::NetForbidden.class_for_platform(false),
            ErrorClass::Permanent
        );
        // 其它码不受平台开关影响。
        assert_eq!(
            ErrCode::NetTimeout.class_for_platform(true),
            ErrorClass::Retryable
        );
        assert_eq!(
            ErrCode::AuthExpired.class_for_platform(true),
            ErrorClass::Fatal
        );
    }

    #[test]
    fn stream_ended_is_not_an_error() {
        // 正常下播绝不能被判成可重试——否则一场直播会被切成十几段。
        assert!(!ErrCode::StreamEnded.is_retryable());
        assert!(!ErrCode::StreamEnded.class().is_alert());
        assert!(ErrCode::StreamEnded.stops_recording());
    }

    #[test]
    fn only_auth_expired_refreshes_credentials() {
        assert!(ErrCode::AuthExpired.needs_credential_refresh());
        for c in ErrCode::all() {
            if *c != ErrCode::AuthExpired {
                assert!(!c.needs_credential_refresh(), "{c:?} 不该触发刷新");
            }
        }
    }

    #[test]
    fn http_status_mapping() {
        assert_eq!(ErrCode::from_http_status(403), Some(ErrCode::NetForbidden));
        assert_eq!(ErrCode::from_http_status(418), Some(ErrCode::NetForbidden));
        assert_eq!(ErrCode::from_http_status(429), Some(ErrCode::NetRateLimit));
        assert_eq!(ErrCode::from_http_status(401), Some(ErrCode::AuthExpired));
        // 404 不归类：HLS 分片 404 常是「还没生成」，交给分片层自己重试。
        assert_eq!(ErrCode::from_http_status(404), None);
        assert_eq!(ErrCode::from_http_status(200), None);
        assert_eq!(ErrCode::from_http_status(500), None);
    }

    #[test]
    fn api_code_for_mapped_status_matches_errcode() {
        // HTTP 错误体的 `code` 必须由 ErrCode 统一给出，而不是各层自造字符串。
        for (status, want) in [
            (401, "AUTH_EXPIRED"),
            (403, "NET_FORBIDDEN"),
            (418, "NET_FORBIDDEN"),
            (429, "NET_RATE_LIMIT"),
        ] {
            let code = ErrCode::from_http_status(status).expect("映射存在");
            assert_eq!(code.as_str(), want, "HTTP {status} 的统一码漂移");
        }
        // 未映射的状态不能借用统一码，否则 404 会被前端当成 CDN 故障。
        assert_eq!(ErrCode::from_http_status(404), None);
        assert_eq!(ErrCode::from_http_status(500), None);
    }

    #[test]
    fn alert_keys_are_lower_snake_case_and_unique() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for c in ErrCode::all() {
            let k = c.alert_key();
            assert!(
                k.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                "{k} 不是小写下划线"
            );
            assert!(seen.insert(k), "{k} 重复");
        }
        let mut seen2 = HashSet::new();
        for k in alert_key::ALL {
            assert!(seen2.insert(*k), "告警键 {k} 重复");
        }
    }

    #[test]
    fn alert_key_module_matches_documented_set() {
        // `17§13.5` 列出的六个键必须在表里。
        for k in [
            "disk_low",
            "disk_ok",
            "disk_error",
            "cookie_invalid",
            "decrypt_failed",
            "permanent_error",
        ] {
            assert!(alert_key::ALL.contains(&k), "缺告警键 {k}");
        }
    }

    #[test]
    fn auth_expired_maps_to_cookie_invalid_alert() {
        // token 失效与 cookie 失效是同一件事，告警键必须一致，
        // 否则「cookie 过期」的规则永远收不到 `AUTH_EXPIRED`。
        assert_eq!(ErrCode::AuthExpired.alert_key(), alert_key::COOKIE_INVALID);
    }

    #[test]
    fn classes_are_exhaustive_and_labelled() {
        assert_eq!(ErrorClass::all().len(), 4);
        let labels: Vec<&str> = ErrorClass::all().iter().map(|c| c.as_str()).collect();
        assert_eq!(labels, vec!["retryable", "permanent", "fatal", "normal"]);
        assert!(ErrorClass::Permanent.is_alert());
        assert!(ErrorClass::Fatal.is_alert());
        assert!(!ErrorClass::Retryable.is_alert());
    }

    #[test]
    fn all_codes_are_covered_once() {
        let all = ErrCode::all();
        assert_eq!(all.len(), 7);
        let mut seen = std::collections::HashSet::new();
        for c in all {
            assert!(seen.insert(c.as_str()));
        }
    }
}
