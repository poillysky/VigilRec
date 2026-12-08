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
    #[error("暂不支持: {0}")]
    Unsupported(String),
    #[error("网络错误: {0}")]
    Network(#[from] vigilrec_net::NetError),
    #[error("解密失败: {0}")]
    Decrypt(String),
}

impl SourceError {
    /// 是否可重试（下一轮再探）。
    pub fn retryable(&self) -> bool {
        !matches!(self, SourceError::Decrypt(_))
    }

    /// 建议的暂停时长（None=常规轮询间隔 / 按 retry_after）。
    /// 对齐 §4 分类表：Auth 10min、Upstream/Unsupported 5min、Decrypt 永久。
    pub fn pause(&self) -> Option<Duration> {
        match self {
            SourceError::Auth(_) => Some(Duration::from_secs(600)),
            SourceError::Upstream(_) | SourceError::Unsupported(_) => {
                Some(Duration::from_secs(300))
            }
            SourceError::RateLimited { retry_after, .. } => *retry_after,
            SourceError::Offline | SourceError::Network(_) => None,
            SourceError::Decrypt(_) => None,
        }
    }

    /// 错误类别短名（事件/日志用）。
    pub fn kind(&self) -> &'static str {
        match self {
            SourceError::Offline => "offline",
            SourceError::Auth(_) => "auth",
            SourceError::RateLimited { .. } => "rate_limited",
            SourceError::Upstream(_) => "upstream",
            SourceError::Unsupported(_) => "unsupported",
            SourceError::Network(_) => "network",
            SourceError::Decrypt(_) => "decrypt",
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
