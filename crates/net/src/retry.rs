//! `Retry-After` 解析（C9）。
//!
//! 各平台限流时给的 `Retry-After` 都是「数字秒」；HTTP 日期格式极少见，
//! 且解析日期要引时间库，这里保守回落到调用方给的默认值（如 30s）。

use crate::HttpResponse;
use std::time::Duration;

/// 读 `retry-after` 头（数字秒），缺失或非数字返回 `default`。
pub fn retry_after(resp: &HttpResponse, default: Duration) -> Duration {
    resp.header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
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
}
