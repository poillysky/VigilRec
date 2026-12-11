//! 单文件 MP4 断点续传（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.5.4）。
//!
//! 直链 MP4（Stripchat 回放、归档下载）与 HLS 分片不同：只有一个 URL，
//! 断了必须靠 HTTP `Range` 从断点续。服务器行为必须分清三态：
//!
//! | 请求 | 响应 | 处置 |
//! |---|---|---|
//! | `Range: bytes=N-` | `206` | 续写（Append） |
//! | `Range: bytes=N-` | `200` | 服务器忽略 Range → **从头重下**（Restart） |
//! | `Range: bytes=N-` | `416` | 断点已越界（远端变小）→ 从头重下 |
//!
//! 关键点：`200` 时必须**清空 partial 再写**。若按续写处理会得到「前半段旧内容 +
//! 后半段新内容」的拼接文件，播放器只在尾部报错，排查成本极高。
//!
//! 重试沿用同一 partial 路径（一次解析多次用），避免每次重试生成新文件名导致
//! 磁盘上堆一排半截文件；1 小时 deadline 兜底防死循环。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use vigilrec_net::{ChunkSink, HttpClient, NetError, StreamHead};

use crate::limiter::{CancelFlag, DownloadRateLimiter, DownloadTimeouts};

/// 总时长兜底（1 小时）。
pub const MP4_DEADLINE: Duration = Duration::from_secs(3600);
/// 重试退避（对齐参考实现的固定阶梯：前三次 5s，第 4 次 10s，之后 20s）。
pub const RETRY_DELAY_STEPS: [u64; 3] = [5, 10, 20];

/// partial 路径后缀。
pub const MP4_PART_SUFFIX: &str = ".part";

/// 续传判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeMode {
    /// 服务器支持续传，从已有字节之后开始。
    Append,
    /// 服务器忽略 Range 或断点越界，必须从头重下。
    Restart,
    /// 其它非预期状态，按网络错误处理。
    Unexpected,
}

impl ResumeMode {
    /// 是否需要清空 partial。
    pub fn needs_restart(self) -> bool {
        matches!(self, Self::Restart)
    }
}

/// 由状态码判续传模式。
///
/// 416 也归 `Restart`：断点越界说明远端文件变小/换了，续写只会拼出坏文件。
pub fn resume_mode(status: u16) -> ResumeMode {
    match status {
        206 => ResumeMode::Append,
        200 | 416 => ResumeMode::Restart,
        _ => ResumeMode::Unexpected,
    }
}

/// 重试退避（`attempt` 从 1 开始）。
pub fn retry_delay(attempt: u32, remaining: Duration) -> Duration {
    let secs = match attempt {
        0..=3 => RETRY_DELAY_STEPS[0],
        4 => RETRY_DELAY_STEPS[1],
        _ => RETRY_DELAY_STEPS[2],
    };
    Duration::from_secs(secs).min(remaining)
}

/// 剩余时间（已过期返回 `None`）。
pub fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(vigilrec_config::clock::mono())
        .filter(|d| !d.is_zero())
}

/// 解析 `Content-Range: bytes a-b/total`。
///
/// 只接受 `start <= end && end < total` 的严格形态——`bytes */50`、`bytes 0-50/50`
/// 这类越界/占位形态一律 `None`，不能当成合法区间。
pub fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total: u64 = total.trim().parse().ok()?;
    if start <= end && end < total {
        Some((start, end, total))
    } else {
        None
    }
}

/// 单文件下载器。
#[derive(Debug, Clone)]
pub struct Mp4Downloader {
    /// 总时长兜底。
    pub deadline: Duration,
    /// 三套超时（只用 mp4 那套）。
    pub timeouts: DownloadTimeouts,
}

impl Default for Mp4Downloader {
    fn default() -> Self {
        Self {
            deadline: MP4_DEADLINE,
            timeouts: DownloadTimeouts::default(),
        }
    }
}

impl Mp4Downloader {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖兜底时长。
    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d;
        self
    }

    /// 覆盖超时配置。
    pub fn with_timeouts(mut self, t: DownloadTimeouts) -> Self {
        self.timeouts = t;
        self
    }

    /// 下载到 `dest`（内部用 `dest.part` 承载中间态）。
    ///
    /// 返回最终文件字节数。
    pub async fn download(
        &self,
        client: &dyn HttpClient,
        url: &str,
        headers: &[(String, String)],
        dest: &Path,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> Result<u64, NetError> {
        let part = mp4_part_path(dest);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| NetError::Request(format!("创建目录失败: {e}")))?;
        }

        let deadline = vigilrec_config::clock::mono() + self.deadline;
        let mut attempt = 0u32;
        let mut last_err = String::new();

        loop {
            if cancel.is_cancelled() {
                return Err(NetError::RateLimited("下载已取消".into()));
            }
            let Some(remaining) = remaining_until(deadline) else {
                return Err(NetError::Timeout(format!(
                    "MP4 下载超过 {:?} 仍未完成：{last_err}",
                    self.deadline
                )));
            };

            match self
                .attempt(
                    client, url, headers, dest, &part, limiter, cancel, remaining,
                )
                .await
            {
                Ok(()) => {
                    let size = tokio::fs::metadata(&part)
                        .await
                        .map(|m| m.len())
                        .map_err(|e| NetError::Request(format!("读 partial 大小失败: {e}")))?;
                    tokio::fs::rename(&part, dest)
                        .await
                        .map_err(|e| NetError::Request(format!("rename 失败: {e}")))?;
                    return Ok(size);
                }
                Err(AttemptError::Cancelled) => {
                    return Err(NetError::RateLimited("下载已取消".into()));
                }
                Err(AttemptError::Fatal(msg)) => {
                    return Err(NetError::Request(msg));
                }
                Err(AttemptError::Retry(msg)) => {
                    last_err = msg;
                    attempt = attempt.saturating_add(1);
                    let remaining = remaining_until(deadline).unwrap_or_default();
                    if remaining.is_zero() {
                        return Err(NetError::Timeout(format!(
                            "MP4 下载超过 {:?} 仍未完成：{last_err}",
                            self.deadline
                        )));
                    }
                    let delay = retry_delay(attempt, remaining);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt(
        &self,
        client: &dyn HttpClient,
        url: &str,
        headers: &[(String, String)],
        dest: &Path,
        part: &Path,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
        remaining: Duration,
    ) -> Result<(), AttemptError> {
        let existing = tokio::fs::metadata(part)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let mut req_headers: Vec<(String, String)> = headers.to_vec();
        if existing > 0 {
            req_headers.push(("Range".to_string(), format!("bytes={existing}-")));
        }

        let mut sink = FileSink {
            file: None,
            existing,
            append: None,
            path: part.to_path_buf(),
            limiter,
            cancel,
            received: 0,
            cancelled: false,
            mode: None,
        };

        let head: StreamHead = match tokio::time::timeout(
            self.timeouts.mp4().min(remaining),
            client.get_stream(url, &req_headers, &mut sink),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => {
                if sink.cancelled {
                    return Err(AttemptError::Cancelled);
                }
                return Err(AttemptError::Retry(format!("请求失败: {e}")));
            }
            Err(_) => {
                if sink.cancelled {
                    return Err(AttemptError::Cancelled);
                }
                return Err(AttemptError::Retry("MP4 请求超时".into()));
            }
        };

        if cancel.is_cancelled() || sink.cancelled {
            return Err(AttemptError::Cancelled);
        }

        // 判定续传模式：sink 已在 on_head 里按模式打开了文件，这里只做一致性校验
        match sink.mode.unwrap_or_else(|| resume_mode(head.status)) {
            ResumeMode::Append => {
                if let Some(cr) = head.header("content-range").and_then(parse_content_range) {
                    // 服务器回的起点必须是我们要的起点，否则内容会错位
                    if cr.0 != existing {
                        return Err(AttemptError::Fatal(format!(
                            "服务器返回区间起点 {} 与断点 {existing} 不一致",
                            cr.0
                        )));
                    }
                } else if existing > 0 {
                    // 206 却没 Content-Range：无法确认内容对齐，重来
                    return Err(AttemptError::Retry("206 缺少 Content-Range".into()));
                }
            }
            ResumeMode::Restart => {
                if existing > 0 {
                    tracing::debug!(
                        path = %part.display(),
                        status = head.status,
                        "服务器不支持续传，从头重下 MP4"
                    );
                }
            }
            ResumeMode::Unexpected => {
                return Err(AttemptError::Retry(format!("非预期状态码 {}", head.status)));
            }
        }

        // 状态码为 2xx 才算成功体；非 2xx 已由 sink 写入无意义数据，删掉重来
        if !(200..300).contains(&head.status) {
            let _ = tokio::fs::remove_file(part).await;
            return Err(AttemptError::Retry(format!("HTTP {}", head.status)));
        }
        // 完整性校验：有 Content-Length 时必须收到足量字节
        if let Some(cl) = head.content_length() {
            if sink.received != cl {
                return Err(AttemptError::Retry(format!(
                    "响应不完整：声明 {cl} 字节，实收 {} 字节",
                    sink.received
                )));
            }
        }

        // 校验总长：206 时 Content-Range 的 total 必须与已有+实收一致
        if head.status == 206 {
            if let Some(cr) = head.header("content-range").and_then(parse_content_range) {
                let total = existing.saturating_add(sink.received);
                if total != cr.2 {
                    return Err(AttemptError::Retry(format!(
                        "总长不一致：{total} vs 远端 {}",
                        cr.2
                    )));
                }
            }
        }

        if let Some(f) = sink.file.take() {
            let mut f = f;
            f.flush()
                .await
                .map_err(|e| AttemptError::Retry(format!("flush 失败: {e}")))?;
            f.sync_all()
                .await
                .map_err(|e| AttemptError::Retry(format!("sync 失败: {e}")))?;
        }
        let _ = dest;
        Ok(())
    }
}

/// 落盘 sink（按续传模式决定 append/truncate）。
///
/// 打开文件的时机是 [`ChunkSink::on_head`] 而**不是**首块数据到达时：
/// 必须先看状态码才知道该续写还是该清空，晚一步就会写出拼接文件。
struct FileSink<'a> {
    file: Option<tokio::fs::File>,
    /// 已存在的字节数（`Range` 起点）。
    existing: u64,
    /// 服务器是否接受续传；`None` 表示尚未收到响应头。
    append: Option<bool>,
    path: PathBuf,
    limiter: &'a DownloadRateLimiter,
    cancel: &'a CancelFlag,
    received: u64,
    cancelled: bool,
    mode: Option<ResumeMode>,
}

#[async_trait::async_trait]
impl ChunkSink for FileSink<'_> {
    async fn on_head(&mut self, head: &StreamHead) -> Result<(), NetError> {
        let mode = resume_mode(head.status);
        self.mode = Some(mode);
        self.append = Some(matches!(mode, ResumeMode::Append) && self.existing > 0);
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create(true);
        if self.append == Some(true) {
            opts.append(true);
        } else {
            // 从头写必须 truncate：否则新内容比旧内容短时尾部会残留旧字节
            opts.truncate(true);
        }
        self.file = Some(
            opts.open(&self.path)
                .await
                .map_err(|e| NetError::Request(format!("打开 partial 失败: {e}")))?,
        );
        Ok(())
    }

    async fn chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(NetError::RateLimited("下载已取消".into()));
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.file.is_none() {
            // on_head 未被调用（不该发生）：按从头写处理，绝不当成续写
            self.on_head(&StreamHead {
                status: 200,
                headers: Vec::new(),
            })
            .await?;
        }
        if !self.limiter.wait_for_bytes(data.len(), self.cancel).await {
            self.cancelled = true;
            return Err(NetError::RateLimited("限速等待被取消".into()));
        }
        if let Some(f) = self.file.as_mut() {
            f.write_all(data)
                .await
                .map_err(|e| NetError::Request(format!("写 partial 失败: {e}")))?;
        }
        self.received = self.received.saturating_add(data.len() as u64);
        Ok(())
    }
}

enum AttemptError {
    Retry(String),
    Fatal(String),
    Cancelled,
}

/// MP4 的 partial 路径。
pub fn mp4_part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(MP4_PART_SUFFIX);
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_strict_parse() {
        assert_eq!(parse_content_range("bytes 0-0/50"), Some((0, 0, 50)));
        assert_eq!(
            parse_content_range("bytes 100-199/1000"),
            Some((100, 199, 1000))
        );
        for bad in [
            "bytes 1-0/50",
            "bytes 0-50/50",
            "bytes 0-0/*",
            "bytes */50",
            "garbage",
            "bytes 0-0",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad} 不应被接受");
        }
    }

    #[test]
    fn resume_modes() {
        assert_eq!(resume_mode(206), ResumeMode::Append);
        assert_eq!(resume_mode(200), ResumeMode::Restart);
        assert_eq!(resume_mode(416), ResumeMode::Restart);
        assert_eq!(resume_mode(403), ResumeMode::Unexpected);
        assert_eq!(resume_mode(500), ResumeMode::Unexpected);
        assert!(ResumeMode::Restart.needs_restart());
        assert!(!ResumeMode::Append.needs_restart());
    }

    #[test]
    fn retry_ladder_is_fixed_and_clamped() {
        let remaining = Duration::from_secs(60);
        assert_eq!(retry_delay(1, remaining), Duration::from_secs(5));
        assert_eq!(retry_delay(3, remaining), Duration::from_secs(5));
        assert_eq!(retry_delay(4, remaining), Duration::from_secs(10));
        assert_eq!(retry_delay(9, remaining), Duration::from_secs(20));
        // 剩余时间不足时按剩余时间走，不能睡过头
        assert_eq!(
            retry_delay(9, Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn remaining_expires() {
        assert!(remaining_until(Instant::now() + Duration::from_secs(5)).is_some());
        assert!(remaining_until(Instant::now()).is_none());
    }

    #[test]
    fn part_path_suffix() {
        assert_eq!(
            mp4_part_path(Path::new("/tmp/a/video.mp4")),
            PathBuf::from("/tmp/a/video.mp4.part")
        );
    }

    #[test]
    fn deadline_matches_doc() {
        assert_eq!(MP4_DEADLINE, Duration::from_secs(3600));
        assert_eq!(Mp4Downloader::new().deadline, MP4_DEADLINE);
    }
}
