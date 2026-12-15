//! L1 错误模型（对齐 06-L1适配器扩展规范 §4）。
//!
//! 状态机据 [`SourceError`] 变体决定退避/暂停/告警；禁止用 anyhow 一把梭导致无法分类。

use std::time::Duration;

/// 平台适配错误。
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("房间未开播")]
    Offline,
    #[error("需要登录/凭据失效: {0}")]
    Auth(String),
    #[error("上游限流: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("上游协议/结构变化: {0}")]
    Upstream(String),
    /// 无法判定（平台返回的对象不存在/空体等，但不足以判死）。
    ///
    /// 专门给「404 不等于下播、也不等于删号」这类场景用（docs/04 §5 硬规则 3）：
    /// 适配器把它翻译成 [`crate::types::LiveStatus::Unknown`]，由编排层保留上次
    /// 状态并按常规间隔重试，**不摘队、不误判离线**。
    #[error("无法判定: {0}")]
    Unknown(String),
    #[error("暂不支持: {0}")]
    Unsupported(String),
    #[error("网络错误: {0}")]
    Network(#[from] vigilrec_net::NetError),
    #[error("解密失败: {0}")]
    Decrypt(String),
    /// 平台权限错误（如鲍鱼游客 1003 换号后仍 1003）：该房间不值得再重试。
    ///
    /// 与 `Auth`（凭据失效，换凭据后可恢复）不同：这是「这条房间走不通」的
    /// 终局判定，调度侧 `Recovery::Stop` → 解除武装、移出待办（不再重试该房间）。
    #[error("权限错误: {0}")]
    Denied(String),
}

impl SourceError {
    /// 是否可重试（下一轮再探）。
    pub fn retryable(&self) -> bool {
        !matches!(self, SourceError::Decrypt(_) | SourceError::Denied(_))
    }

    /// 建议的暂停时长（None=常规轮询间隔 / 按 retry_after）。
    /// 对齐 §4 分类表：Auth 10min、Upstream/Unsupported 5min、Decrypt 永久。
    pub fn pause(&self) -> Option<Duration> {
        // 与 `LiveStatus::backoff` 共用 `RetryPolicy`（U4），避免两张表口径漂移。
        crate::retry::RetryPolicy::default().for_error(self)
    }

    /// 错误类别短名（事件/日志用）。
    pub fn kind(&self) -> &'static str {
        match self {
            SourceError::Offline => "offline",
            SourceError::Auth(_) => "auth",
            SourceError::RateLimited { .. } => "rate_limited",
            SourceError::Upstream(_) => "upstream",
            SourceError::Unknown(_) => "unknown",
            SourceError::Unsupported(_) => "unsupported",
            SourceError::Network(_) => "network",
            SourceError::Decrypt(_) => "decrypt",
            SourceError::Denied(_) => "denied",
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn retryable_matrix() {
        assert!(SourceError::Offline.retryable());
        assert!(SourceError::Auth("x".into()).retryable());
        assert!(!SourceError::Decrypt("x".into()).retryable());
    }

    #[test]
    fn pause_matrix() {
        assert_eq!(
            SourceError::Auth("x".into()).pause(),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            SourceError::Upstream("x".into()).pause(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(SourceError::Offline.pause(), None);
        // 无法判定不硬塞退避（404/空体不该冻结房间 5 分钟）。
        assert_eq!(SourceError::Unknown("404".into()).pause(), None);
        assert_eq!(SourceError::Unknown("404".into()).kind(), "unknown");
        assert!(SourceError::Unknown("404".into()).retryable());
        assert_eq!(
            SourceError::RateLimited {
                message: "x".into(),
                retry_after: Some(Duration::from_secs(60))
            }
            .pause(),
            Some(Duration::from_secs(60))
        );
    }
}
