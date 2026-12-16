//! 退避策略唯一表（`LiveStatus::backoff` 与 `SourceError::pause` 共用）。
//!
//! 以前两张表各写一份：状态机走 `backoff()` 的 180/300s，错误分类走
//! `pause()` 的 300/600s，同类情况（限流/鉴权）容易出现「状态说 3 分钟、
//! 错误说 10 分钟」的口径漂移。现在数值只在这里维护，两边都委托本类型。

use std::time::Duration;

use crate::error::SourceError;
use crate::types::LiveStatus;

/// 分级退避参数（秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 私秀/P2P/群秀/门票：短暂不可录，靠近常规间隔重试。
    pub private_secs: u64,
    /// 长期离线。
    pub long_offline_secs: u64,
    /// 账号不存在（终态，仅决定最后一次确认间隔）。
    pub not_found_secs: u64,
    /// 上游限流。
    pub rate_limited_secs: u64,
    /// 受限/封禁/需登录（状态侧）。
    pub restricted_secs: u64,
    /// 凭据失效（错误侧）。
    pub auth_secs: u64,
    /// 上游协议/结构变化或不支持。
    pub upstream_secs: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            private_secs: 5,
            long_offline_secs: 300,
            not_found_secs: 300,
            rate_limited_secs: 180,
            restricted_secs: 300,
            auth_secs: 600,
            upstream_secs: 300,
        }
    }
}

impl RetryPolicy {
    /// 平台状态 → 建议暂停时长（`None` = 常规轮询）。
    pub fn for_status(&self, status: LiveStatus) -> Option<Duration> {
        match status {
            LiveStatus::Public | LiveStatus::Offline | LiveStatus::Idle | LiveStatus::Unknown => {
                None
            }
            LiveStatus::Private
            | LiveStatus::VirtualPrivate
            | LiveStatus::P2P
            | LiveStatus::GroupShow
            | LiveStatus::Ticket
            | LiveStatus::Point
            | LiveStatus::PerMinute
            | LiveStatus::Stalled => Some(Duration::from_secs(self.private_secs)),
            LiveStatus::LongOffline => Some(Duration::from_secs(self.long_offline_secs)),
            LiveStatus::NotFound => Some(Duration::from_secs(self.not_found_secs)),
            LiveStatus::RateLimited => Some(Duration::from_secs(self.rate_limited_secs)),
            LiveStatus::Restricted | LiveStatus::Blocked | LiveStatus::AuthRequired => {
                Some(Duration::from_secs(self.restricted_secs))
            }
            // 平台报在播但本端通道不支持（VR/游戏等）：重试也拿不到流，
            // 按上游不支持口径慢探，别每轮都去撞同一个房间。
            LiveStatus::Unsupported => Some(Duration::from_secs(self.upstream_secs)),
        }
    }

    /// 适配错误 → 建议暂停时长（`None` = 常规轮询 / 按 `retry_after`）。
    pub fn for_error(&self, err: &SourceError) -> Option<Duration> {
        match err {
            SourceError::Auth(_) => Some(Duration::from_secs(self.auth_secs)),
            SourceError::Upstream(_) | SourceError::Unsupported(_) => {
                Some(Duration::from_secs(self.upstream_secs))
            }
            SourceError::RateLimited { retry_after, .. } => *retry_after,
            SourceError::Offline
            | SourceError::Network(_)
            | SourceError::Unknown(_)
            | SourceError::Decrypt(_)
            | SourceError::Denied(_) => None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn status_and_error_tables_agree_on_shared_categories() {
        let p = RetryPolicy::default();
        assert_eq!(
            p.for_status(LiveStatus::RateLimited),
            Some(Duration::from_secs(180))
        );
        assert_eq!(
            p.for_status(LiveStatus::AuthRequired),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            p.for_error(&SourceError::Auth("x".into())),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            p.for_error(&SourceError::Upstream("x".into())),
            Some(Duration::from_secs(300))
        );
        assert_eq!(p.for_status(LiveStatus::Unknown), None);
        assert_eq!(p.for_error(&SourceError::Unknown("404".into())), None);
    }
}
