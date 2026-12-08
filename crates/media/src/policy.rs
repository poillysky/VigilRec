//! 分片验收策略 `SegmentPolicy`（对齐 `docs/2-分层设计/11-媒体面.md` §6.7
//! 与 `docs/3-专题/21-收流协议规范总表.md` §1.3）。
//!
//! 四协议（HLS/FLV/Direct/WebRTC）共用同一验收对象：拿到一次分片响应后，由本模块判定
//! `Accept` / `Retry` / `Permanent`，状态机据此决定重试、跳过还是停录。
//!
//! 设计要点：
//! - **HTML 一律 `Permanent`**：CDN 的 404/错误页常常回 200 + HTML，当成媒体写盘会写坏整段。
//! - 未列入 `permanent_status` / `retry_status` 的非 2xx 一律 `Retry`（保守，不轻易判死）。
//! - `content_length` 校验只在响应**声明了**长度时生效，chunked 响应跳过。

/// 验收结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentReject {
    /// 通过：可以落盘。
    Accept,
    /// 可重试：退避后重下同一分片。
    Retry,
    /// 永久失败：该分片放弃（记缺口账本），不重试。
    Permanent,
}

impl SegmentReject {
    /// 是否通过。
    pub fn is_accept(self) -> bool {
        matches!(self, SegmentReject::Accept)
    }

    /// 是否可重试。
    pub fn is_retry(self) -> bool {
        matches!(self, SegmentReject::Retry)
    }

    /// 是否永久失败。
    pub fn is_permanent(self) -> bool {
        matches!(self, SegmentReject::Permanent)
    }
}

/// 一次分片响应的验收输入（只保留判定需要的字段，避免耦合 HTTP 层类型）。
#[derive(Debug, Clone, Copy)]
pub struct SegmentResponse<'a> {
    /// HTTP 状态码。
    pub status: u16,
    /// `Content-Length` 声明值（chunked/未声明为 `None`）。
    pub content_length: Option<u64>,
    /// `Content-Type`（未给出为 `None`）。
    pub content_type: Option<&'a str>,
    /// 实际收到的字节数。
    pub received_bytes: usize,
    /// 正文首字节（用于 `<` 判 HTML）。语义为「首个**非空白**字节」——
    /// 对齐 girlscam `check_body`：先跳过前导空白再判 `<`，避免 CDN 错误页以
    /// 换行/空格开头（`\n<!DOCTYPE html>…`）时漏判 HTML 而把错误页当媒体落盘。
    pub first_byte: Option<u8>,
}

impl<'a> SegmentResponse<'a> {
    /// 构造：只给状态码与正文（最常见用法）。
    pub fn new(status: u16, body: &'a [u8]) -> Self {
        Self {
            status,
            content_length: None,
            content_type: None,
            received_bytes: body.len(),
            first_byte: first_non_whitespace(body),
        }
    }

    /// 带上 `Content-Length`。
    pub fn with_content_length(mut self, len: Option<u64>) -> Self {
        self.content_length = len;
        self
    }

    /// 带上 `Content-Type`。
    pub fn with_content_type(mut self, ct: Option<&'a str>) -> Self {
        self.content_type = ct;
        self
    }
}

/// 取正文首个非空白字节（对齐 girlscam `check_body` 跳过前导空白再判 `<`）。
fn first_non_whitespace(body: &[u8]) -> Option<u8> {
    body.iter().find(|b| !b.is_ascii_whitespace()).copied()
}

/// 分片验收策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPolicy {
    /// 最小字节数，低于视为无效（默认 512）。
    pub min_bytes: usize,
    /// 拒绝 HTML 响应（默认 true）。
    pub reject_html: bool,
    /// 校验 `Content-Length` 与实际字节数一致（默认 true）。
    pub verify_content_length: bool,
    /// 永久失败状态码（默认 404/410/451）。
    pub permanent_status: Vec<u16>,
    /// 可重试状态码（默认 403/408/425/429/5xx）。
    pub retry_status: Vec<u16>,
    /// 单分片最大尝试次数（默认 3）。
    pub max_attempts: u32,
    /// 重试退避基数（毫秒，默认 300）。
    pub backoff_ms: u64,
}

/// 默认最小分片字节数。
pub const DEFAULT_MIN_BYTES: usize = 512;
/// 默认最大尝试次数。
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// 默认退避基数（毫秒）。
pub const DEFAULT_BACKOFF_MS: u64 = 300;
/// 默认永久失败状态码。
pub const DEFAULT_PERMANENT_STATUS: [u16; 3] = [404, 410, 451];
/// 默认可重试状态码。
pub const DEFAULT_RETRY_STATUS: [u16; 8] = [403, 408, 425, 429, 500, 502, 503, 504];

impl Default for SegmentPolicy {
    fn default() -> Self {
        Self {
            min_bytes: DEFAULT_MIN_BYTES,
            reject_html: true,
            verify_content_length: true,
            permanent_status: DEFAULT_PERMANENT_STATUS.to_vec(),
            retry_status: DEFAULT_RETRY_STATUS.to_vec(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff_ms: DEFAULT_BACKOFF_MS,
        }
    }
}

impl SegmentPolicy {
    /// 判定一次分片响应。
    ///
    /// 判定顺序（顺序即语义，改动会改变线上行为）：
    /// 1. 状态码在 `permanent_status` → `Permanent`（先于一切，410 带 HTML 也照样永久失败）。
    /// 2. 状态码非 2xx：在 `retry_status` → `Retry`；否则也 `Retry`（保守）。
    /// 3. HTML 响应 → `Permanent`。
    /// 4. 字节数 < `min_bytes` → `Retry`（可能是边缘未同步，重试有效）。
    /// 5. `Content-Length` 不一致 → `Retry`（截断）。
    pub fn judge(&self, resp: &SegmentResponse<'_>) -> SegmentReject {
        if self.permanent_status.contains(&resp.status) {
            return SegmentReject::Permanent;
        }
        if !(200..300).contains(&resp.status) {
            // 明确可重试的与未登记的一律重试：多试一次的代价远小于误判死流。
            return SegmentReject::Retry;
        }
        if self.reject_html && self.looks_like_html(resp) {
            return SegmentReject::Permanent;
        }
        if resp.received_bytes < self.min_bytes {
            return SegmentReject::Retry;
        }
        if self.verify_content_length {
            if let Some(declared) = resp.content_length {
                if declared != resp.received_bytes as u64 {
                    return SegmentReject::Retry;
                }
            }
        }
        SegmentReject::Accept
    }

    /// 是否像 HTML（`Content-Type` 含 `text/html` 或首个非空白字节为 `<`）。
    fn looks_like_html(&self, resp: &SegmentResponse<'_>) -> bool {
        if let Some(ct) = resp.content_type {
            let ct = ct.trim().to_ascii_lowercase();
            if ct.starts_with("text/html") || ct.contains("application/xhtml") {
                return true;
            }
        }
        resp.first_byte == Some(b'<')
    }
    /// 第 `attempt` 次失败后的退避时长（`attempt` 从 1 开始）。
    pub fn backoff_for(&self, attempt: u32) -> std::time::Duration {
        std::time::Duration::from_millis(self.backoff_ms.saturating_mul(attempt.max(1) as u64))
    }

    /// 是否还有重试机会（`attempt` 为已尝试次数）。
    pub fn should_retry(&self, attempt: u32, verdict: SegmentReject) -> bool {
        verdict.is_retry() && attempt < self.max_attempts
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn body(n: usize) -> Vec<u8> {
        vec![0x47u8; n]
    }

    #[test]
    fn permanent_status_wins_over_html() {
        let p = SegmentPolicy::default();
        let mut r = SegmentResponse::new(410, b"<html>gone</html>");
        r.content_type = Some("text/html");
        assert_eq!(p.judge(&r), SegmentReject::Permanent);
    }

    #[test]
    fn unknown_non_2xx_is_retry() {
        let p = SegmentPolicy::default();
        assert_eq!(
            p.judge(&SegmentResponse::new(418, b"teapot")),
            SegmentReject::Retry
        );
        assert_eq!(
            p.judge(&SegmentResponse::new(429, b"slow down")),
            SegmentReject::Retry
        );
        assert_eq!(
            p.judge(&SegmentResponse::new(302, b"")),
            SegmentReject::Retry
        );
    }

    #[test]
    fn html_200_is_permanent() {
        let p = SegmentPolicy::default();
        let b = b"<!DOCTYPE html><html>error</html>";
        assert_eq!(
            p.judge(&SegmentResponse::new(200, b)),
            SegmentReject::Permanent
        );
        // 靠 Content-Type 判定（正文首字节不是 '<'）
        let big = body(1024);
        let r = SegmentResponse::new(200, &big).with_content_type(Some("text/html; charset=utf-8"));
        assert_eq!(p.judge(&r), SegmentReject::Permanent);
    }

    #[test]
    fn html_with_leading_whitespace_is_permanent() {
        // CDN 错误页以换行/空格开头：首个非空白字节仍是 '<'，应判 HTML（对齐 girlscam）。
        let p = SegmentPolicy::default();
        let mut b = Vec::new();
        b.extend_from_slice(b"\r\n \t <!DOCTYPE html><html>oops</html>");
        b.resize(1024, b' ');
        assert_eq!(
            p.judge(&SegmentResponse::new(200, &b)),
            SegmentReject::Permanent
        );
    }

    #[test]
    fn binary_ts_with_leading_noise_is_accepted() {
        // 合法 TS 首字节 0x47 前即便有几个空白字节，也不该被当 HTML。
        let p = SegmentPolicy::default();
        let mut b = vec![b'\n'; 4];
        b.resize(1024, 0x47);
        assert_eq!(
            p.judge(&SegmentResponse::new(200, &b)),
            SegmentReject::Accept
        );
    }

    #[test]
    fn html_rejection_can_be_disabled() {
        let p = SegmentPolicy {
            reject_html: false,
            ..Default::default()
        };
        let big = body(1024);
        let r = SegmentResponse::new(200, &big).with_content_type(Some("text/html"));
        assert_eq!(p.judge(&r), SegmentReject::Accept);
    }

    #[test]
    fn tiny_body_is_retry() {
        let p = SegmentPolicy::default();
        assert_eq!(
            p.judge(&SegmentResponse::new(200, &body(100))),
            SegmentReject::Retry
        );
    }

    #[test]
    fn content_length_mismatch_is_retry() {
        let p = SegmentPolicy::default();
        let b = body(2048);
        let ok = SegmentResponse::new(200, &b).with_content_length(Some(2048));
        assert_eq!(p.judge(&ok), SegmentReject::Accept);
        let short = SegmentResponse::new(200, &b).with_content_length(Some(4096));
        assert_eq!(p.judge(&short), SegmentReject::Retry);
        // 未声明长度（chunked）跳过校验
        let chunked = SegmentResponse::new(200, &b).with_content_length(None);
        assert_eq!(p.judge(&chunked), SegmentReject::Accept);
    }

    #[test]
    fn backoff_grows_linearly_and_retry_budget() {
        let p = SegmentPolicy::default();
        assert_eq!(p.backoff_for(1).as_millis(), 300);
        assert_eq!(p.backoff_for(3).as_millis(), 900);
        assert!(p.should_retry(1, SegmentReject::Retry));
        assert!(p.should_retry(2, SegmentReject::Retry));
        assert!(!p.should_retry(3, SegmentReject::Retry), "第 3 次后放弃");
        assert!(!p.should_retry(1, SegmentReject::Permanent));
        assert!(!p.should_retry(1, SegmentReject::Accept));
    }

    #[test]
    fn default_status_tables_match_doc() {
        let p = SegmentPolicy::default();
        assert_eq!(p.permanent_status, vec![404, 410, 451]);
        assert!(p.retry_status.contains(&403));
        assert!(p.retry_status.contains(&429));
        assert!(p.retry_status.contains(&504));
        assert_eq!(p.min_bytes, 512);
        assert_eq!(p.max_attempts, 3);
        assert_eq!(p.backoff_ms, 300);
    }
}
