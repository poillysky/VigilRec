//! `Retry-After` 解析（C9）。
//!
//! 各平台限流时给的 `Retry-After` 都是「数字秒」；HTTP 日期格式极少见，
//! 且解析日期要引时间库，这里保守回落到调用方给的默认值（如 30s）。

use crate::HttpResponse;
use std::time::Duration;

/// `Retry-After` 上限：异常上游可回 `Retry-After: 86400`，会把全局请求门锁死
/// 一天。封顶 5 分钟（后续退避由调用方自己的重试节奏兜底）。
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// 读 `retry-after` 头（数字秒），缺失或非数字返回 `default`。
pub fn retry_after(resp: &HttpResponse, default: Duration) -> Duration {
    resp.header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
        .min(MAX_RETRY_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp_with(headers: Vec<(String, String)>) -> HttpResponse {
        HttpResponse {
            status: 429,
            body: Vec::new(),
            headers,
        }
    }

    #[test]
    fn parses_seconds_and_falls_back() {
        let with = resp_with(vec![("retry-after".into(), "7".into())]);
        assert_eq!(
            retry_after(&with, Duration::from_secs(30)),
            Duration::from_secs(7)
        );
        let none = resp_with(Vec::new());
        assert_eq!(
            retry_after(&none, Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        let bad = resp_with(vec![("retry-after".into(), "Wed, 21 Oct".into())]);
        assert_eq!(
            retry_after(&bad, Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn clamps_absurd_retry_after() {
        let huge = resp_with(vec![("retry-after".into(), "86400".into())]);
        assert_eq!(retry_after(&huge, Duration::from_secs(30)), MAX_RETRY_AFTER);
    }
}
