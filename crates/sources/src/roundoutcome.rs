//! L1-7 三态轮次结果 `RoundOutcome`（对齐 05§4.3）。
//!
//! 每轮探测/收流结束后的统一结论，供录制核心状态机驱动：
//! - `Progress`：有进展（新增分片/字节），刷新连续空轮/失败计数。
//! - `Idle`：无进展但正常（未开播/暂停），累计到 `record.empty_round_limit` 判下播。
//! - `Retry`：本轮失败，按 `after` 退避重试，累计到 `record.pending_limit` 重建 Session。

use std::time::Duration;

/// 一轮的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundOutcome {
    /// 有进展：本轮新增分片数与字节数。
    Progress { segments: u32, bytes: u64 },
    /// 空闲：无进展但非错误。
    Idle,
    /// 需重试：原因 + 建议退避时长。
    Retry { reason: String, after: Duration },
}

impl RoundOutcome {
    /// 是否计为「有进展」（重置空轮/失败计数）。
    pub fn is_progress(&self) -> bool {
        matches!(self, RoundOutcome::Progress { .. })
    }

    /// 是否为失败轮（累计 pending_limit）。
    pub fn is_retry(&self) -> bool {
        matches!(self, RoundOutcome::Retry { .. })
    }

    /// 构建一次进展。
    pub fn progress(segments: u32, bytes: u64) -> Self {
        RoundOutcome::Progress { segments, bytes }
    }

    /// 构建一次重试。
    pub fn retry(reason: impl Into<String>, after: Duration) -> Self {
        RoundOutcome::Retry {
            reason: reason.into(),
            after,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_variants() {
        let p = RoundOutcome::progress(3, 1024);
        assert!(p.is_progress());
        assert!(!p.is_retry());
        let r = RoundOutcome::retry("timeout", Duration::from_secs(20));
        assert!(r.is_retry());
        assert!(!RoundOutcome::Idle.is_progress());
    }

    #[test]
    fn progress_fields() {
        match RoundOutcome::progress(5, 999) {
            RoundOutcome::Progress { segments, bytes } => {
                assert_eq!(segments, 5);
                assert_eq!(bytes, 999);
            }
            _ => panic!("应为 Progress"),
        }
    }
}
