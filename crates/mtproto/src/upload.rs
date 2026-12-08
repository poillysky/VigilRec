//! 上传编排：`saveBigFilePart` × N + `sendMedia`。
//!
//! 这一层只做**编排与分片规划**，不做网络——网络在 [`crate::transport`]，
//! 序列化在 [`crate::tl`]，加密在 [`crate::crypto`]。把编排单独抽出来的理由是：
//! 分片边界、进度上报、失败重试这三件事的组合最容易出错，而它们全都能
//! 在纯逻辑层用假实现测完，不需要真连 Telegram。
//!
//! 分片规则（`upload.saveBigFilePart`）：
//!
//! - 单块固定 512KB（`MTPROTO_CHUNK_BYTES`），**最后一块可以不满**。
//! - `file_total_parts` 是**总块数**而不是总字节数，写错会让服务端在收齐后
//!   报 `FILE_PARTS_INVALID`。
//! - `file_id` 是 64 位随机数，同一文件的所有分片必须用同一个 `file_id`。
//!   用「文件内容哈希」当 `file_id` 会让重传同一文件命中服务端的缓存，
//!   但 MTProto 的缓存是按 `file_id` 的，语义上等价——这里仍用随机数，
//!   因为随机数不会因为文件被改动一个字节就变，重试语义更清楚。

use std::path::Path;

use crate::session::AuthKey;

/// 单块字节数（与 `vigilrec_notify::mtproto::MTPROTO_CHUNK_BYTES` 一致）。
pub const CHUNK_BYTES: u64 = 512 * 1024;

/// 分片规划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkPlan {
    /// 总块数。
    pub total_parts: u64,
    /// 文件总字节。
    pub total_bytes: u64,
}

impl ChunkPlan {
    /// 按文件大小规划。
    pub fn for_size(size: u64) -> Self {
        Self {
            total_parts: size.div_ceil(CHUNK_BYTES),
            total_bytes: size,
        }
    }

    /// 第 `index` 块的字节范围 `(offset, len)`。
    ///
    /// 越界返 `None` 而不是 panic：调用方按 `0..total_parts` 循环，
    /// 出现越界说明循环变量算错了，这里给出可诊断的 `None` 比崩掉好。
    pub fn range(&self, index: u64) -> Option<(u64, u64)> {
        if index >= self.total_parts {
            return None;
        }
        let offset = index * CHUNK_BYTES;
        let len = (self.total_bytes - offset).min(CHUNK_BYTES);
        Some((offset, len))
    }
}

/// 上传请求。
#[derive(Debug, Clone)]
pub struct UploadRequest {
    /// 本地文件。
    pub path: std::path::PathBuf,
    /// 目标会话（`@channel` / 用户 ID / 群 ID）。
    pub peer: String,
    /// 文件名（Telegram 显示用）。
    pub file_name: String,
    /// 说明文字。
    pub caption: String,
}

/// 上传进度（供上层打日志/发事件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadProgress {
    /// 已完成块数。
    pub done_parts: u64,
    /// 总块数。
    pub total_parts: u64,
    /// 已发送字节。
    pub done_bytes: u64,
    /// 总字节。
    pub total_bytes: u64,
}

impl UploadProgress {
    /// 百分比（0..=100）。
    pub fn percent(&self) -> u8 {
        if self.total_bytes == 0 {
            return 100;
        }
        u8::try_from(self.done_bytes.saturating_mul(100) / self.total_bytes).unwrap_or(100)
    }
}

/// 上传结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadOutcome {
    /// 服务端返回的文件 ID。
    pub file_id: i64,
    /// 服务端返回的访问哈希。
    pub access_hash: i64,
    /// 实际发送字节。
    pub bytes: u64,
    /// 块数。
    pub parts: u64,
}

/// 上传错误。
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    /// 读文件失败。
    #[error("读文件失败：{0}")]
    Io(#[from] std::io::Error),
    /// 文件为空。
    #[error("文件为空，MTProto 不接受 0 字节上传")]
    Empty,
    /// 超过上限。
    #[error("文件 {size} 字节超过 MTProto 上限 {limit} 字节")]
    TooLarge {
        /// 实际大小。
        size: u64,
        /// 上限。
        limit: u64,
    },
    /// 传输失败。
    #[error("传输失败：{0}")]
    Transport(#[from] crate::transport::TransportError),
    /// 服务端语义层拒绝（`boolFalse` / 构造器不符 / 应答为空）。
    ///
    /// 与 [`Self::Transport`] 分开：传输失败可以原样重试，语义拒绝重试
    /// 多少次都是同一个结果，上层据此决定「重传这一片」还是「整单放弃」。
    #[error("服务端拒绝：{0}")]
    Rejected(String),
}

/// 上传回调类型。
///
/// **必须 `+ Send`**：`upload_file` 要能在 `tokio::spawn` 出去的 future 里用
/// （成品通知就是从一个 `async fn` 里调的），而 `&mut dyn FnMut` 不带 `Send`
/// 会让整个 future 失去 `Send`，报「cannot be sent between threads safely」。
pub type ProgressFn<'a> = &'a mut (dyn FnMut(UploadProgress) + Send);

/// 上传一个文件。
///
/// `transport` 用一个 trait 抽象是为了能单测编排逻辑：真实现是
/// [`crate::transport::AbridgedTransport`]，测试里是内存假实现。
/// **不做重试**：重试策略属于上层（`vigilrec_notify` 的分发器已有
/// 「网络错误重试 2 次」的统一逻辑），在这里再叠一层会让实际重试次数
/// 变成 9 次，把一次失败放大成一轮风暴。
pub async fn upload_file<T: ChunkSender>(
    auth: &AuthKey,
    req: &UploadRequest,
    transport: &mut T,
    mut on_progress: Option<ProgressFn<'_>>,
) -> Result<UploadOutcome, UploadError> {
    let meta = tokio::fs::metadata(&req.path).await?;
    let size = meta.len();
    if size == 0 {
        return Err(UploadError::Empty);
    }
    if size > crate::upload::MAX_BYTES {
        return Err(UploadError::TooLarge {
            size,
            limit: MAX_BYTES,
        });
    }
    let plan = ChunkPlan::for_size(size);
    transport.begin(auth, req, &plan).await?;

    let mut done_bytes = 0u64;
    let file_id = transport.file_id();
    for index in 0..plan.total_parts {
        let (offset, len) = plan
            .range(index)
            .ok_or_else(|| std::io::Error::other("分片索引越界"))?;
        let data = read_range(&req.path, offset, len).await?;
        transport
            .send_part(file_id, index, plan.total_parts, &data)
            .await?;
        done_bytes += len;
        // `as_deref_mut` 而不是 `if let Some(cb) = on_progress`：后者会把
        // `Option<&mut _>` 移走，循环第二次就编译不过。
        if let Some(cb) = on_progress.as_deref_mut() {
            cb(UploadProgress {
                done_parts: index + 1,
                total_parts: plan.total_parts,
                done_bytes,
                total_bytes: size,
            });
        }
    }
    transport.finish(req).await
}

/// MTProto 的单文件上限（4GiB）。
pub const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// 读文件的 `[offset, offset+len)` 区间。
///
/// 用 `seek` + `read_exact` 而不是「整文件读进内存再切片」：4GiB 文件
/// 读进内存等于必 OOM，而这个函数在 512KB 粒度上被调用八千多次。
async fn read_range(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, std::io::Error> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
    f.read_exact(&mut buf).await?;
    Ok(buf)
}

/// 分片发送端（真实现 + 测试假实现）。
#[async_trait::async_trait]
pub trait ChunkSender {
    /// 本次上传的 `file_id`。
    fn file_id(&self) -> i64;
    /// 开始上传（`upload.saveBigFilePart` 之前的一次性握手）。
    async fn begin(
        &mut self,
        auth: &AuthKey,
        req: &UploadRequest,
        plan: &ChunkPlan,
    ) -> Result<(), UploadError>;
    /// 发送一块。
    async fn send_part(
        &mut self,
        file_id: i64,
        index: u64,
        total: u64,
        data: &[u8],
    ) -> Result<(), UploadError>;
    /// 收尾（`messages.sendMedia`）。
    async fn finish(&mut self, req: &UploadRequest) -> Result<UploadOutcome, UploadError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSender {
        file_id: i64,
        parts: Vec<(u64, usize)>,
        total_seen: u64,
        fail_at: Option<u64>,
    }

    #[async_trait::async_trait]
    impl ChunkSender for FakeSender {
        fn file_id(&self) -> i64 {
            self.file_id
        }
        async fn begin(
            &mut self,
            _auth: &AuthKey,
            _req: &UploadRequest,
            _plan: &ChunkPlan,
        ) -> Result<(), UploadError> {
            Ok(())
        }
        async fn send_part(
            &mut self,
            _file_id: i64,
            index: u64,
            total: u64,
            data: &[u8],
        ) -> Result<(), UploadError> {
            if self.fail_at == Some(index) {
                return Err(UploadError::Empty);
            }
            self.total_seen = total;
            self.parts.push((index, data.len()));
            Ok(())
        }
        async fn finish(&mut self, _req: &UploadRequest) -> Result<UploadOutcome, UploadError> {
            Ok(UploadOutcome {
                file_id: 42,
                access_hash: 7,
                bytes: self.parts.iter().map(|(_, n)| *n as u64).sum(),
                parts: self.parts.len() as u64,
            })
        }
    }

    fn tmp_file(name: &str, size: usize) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vigilrec-mtp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(name);
        std::fs::write(&p, vec![0x5au8; size]).expect("写测试文件");
        p
    }

    fn auth() -> AuthKey {
        AuthKey::new([1u8; 256], 2, 0)
    }

    fn req(path: &Path) -> UploadRequest {
        UploadRequest {
            path: path.to_path_buf(),
            peer: "@chan".into(),
            file_name: "v.mp4".into(),
            caption: "录制完成".into(),
        }
    }

    #[test]
    fn plan_rounds_up_and_covers_every_byte() {
        let p = ChunkPlan::for_size(CHUNK_BYTES * 2 + 1);
        assert_eq!(p.total_parts, 3);
        assert_eq!(p.range(0), Some((0, CHUNK_BYTES)));
        assert_eq!(p.range(2), Some((CHUNK_BYTES * 2, 1)));
        assert_eq!(p.range(3), None);
        let covered: u64 = (0..p.total_parts)
            .filter_map(|i| p.range(i))
            .map(|(_, n)| n)
            .sum();
        assert_eq!(covered, p.total_bytes);
    }

    #[test]
    fn empty_file_still_has_zero_parts() {
        let p = ChunkPlan::for_size(0);
        assert_eq!(p.total_parts, 0);
        assert_eq!(p.range(0), None);
    }

    #[test]
    fn exact_multiple_does_not_add_a_trailing_part() {
        let p = ChunkPlan::for_size(CHUNK_BYTES * 4);
        assert_eq!(p.total_parts, 4);
        assert_eq!(p.range(3), Some((CHUNK_BYTES * 3, CHUNK_BYTES)));
        assert_eq!(p.range(4), None);
    }

    #[test]
    fn progress_percent_is_monotonic_and_bounded() {
        let p = UploadProgress {
            done_parts: 1,
            total_parts: 4,
            done_bytes: 1,
            total_bytes: 4,
        };
        assert_eq!(p.percent(), 25);
        let full = UploadProgress {
            done_parts: 4,
            total_parts: 4,
            done_bytes: 4,
            total_bytes: 4,
        };
        assert_eq!(full.percent(), 100);
        let zero = UploadProgress {
            done_parts: 0,
            total_parts: 0,
            done_bytes: 0,
            total_bytes: 0,
        };
        assert_eq!(zero.percent(), 100, "0 字节视为已完成，避免除零");
    }

    #[tokio::test]
    async fn uploads_every_part_in_order() {
        let path = tmp_file("small.bin", 1024);
        let mut sender = FakeSender {
            file_id: 9,
            parts: Vec::new(),
            total_seen: 0,
            fail_at: None,
        };
        let out = upload_file(&auth(), &req(&path), &mut sender, None)
            .await
            .expect("应该成功");
        assert_eq!(sender.parts, vec![(0, 1024)]);
        assert_eq!(sender.total_seen, 1);
        assert_eq!(out.bytes, 1024);
        assert_eq!(out.parts, 1);
    }

    #[tokio::test]
    async fn multi_part_upload_reports_progress() {
        let path = tmp_file(
            "multi.bin",
            usize::try_from(CHUNK_BYTES).expect("放得下") + 10,
        );
        let mut sender = FakeSender {
            file_id: 9,
            parts: Vec::new(),
            total_seen: 0,
            fail_at: None,
        };
        let mut seen = Vec::new();
        let mut cb = |p: UploadProgress| seen.push(p);
        upload_file(&auth(), &req(&path), &mut sender, Some(&mut cb))
            .await
            .expect("应该成功");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].done_parts, 1);
        assert_eq!(seen[1].percent(), 100);
        assert_eq!(sender.parts.len(), 2);
        assert_eq!(sender.parts[1].1, 10);
    }

    #[tokio::test]
    async fn empty_file_is_rejected_before_any_part() {
        let path = tmp_file("empty.bin", 0);
        let mut sender = FakeSender {
            file_id: 9,
            parts: Vec::new(),
            total_seen: 0,
            fail_at: None,
        };
        let err = upload_file(&auth(), &req(&path), &mut sender, None)
            .await
            .expect_err("应该拒绝");
        assert!(matches!(err, UploadError::Empty));
        assert!(sender.parts.is_empty(), "空文件不该发任何分片");
    }

    #[tokio::test]
    async fn failure_midway_stops_sending() {
        let path = tmp_file(
            "fail.bin",
            usize::try_from(CHUNK_BYTES).expect("放得下") * 3,
        );
        let mut sender = FakeSender {
            file_id: 9,
            parts: Vec::new(),
            total_seen: 0,
            fail_at: Some(1),
        };
        let err = upload_file(&auth(), &req(&path), &mut sender, None)
            .await
            .expect_err("应该失败");
        assert!(matches!(err, UploadError::Empty));
        assert_eq!(sender.parts.len(), 1, "第 1 块成功后就该停");
    }

    #[tokio::test]
    async fn missing_file_reports_io_error() {
        let path = std::env::temp_dir().join("vigilrec-mtp-missing.bin");
        let _ = std::fs::remove_file(&path);
        let mut sender = FakeSender {
            file_id: 9,
            parts: Vec::new(),
            total_seen: 0,
            fail_at: None,
        };
        let err = upload_file(&auth(), &req(&path), &mut sender, None)
            .await
            .expect_err("应该报错");
        assert!(matches!(err, UploadError::Io(_)));
    }

    #[tokio::test]
    async fn read_range_only_touches_the_requested_window() {
        let path = tmp_file("window.bin", 100);
        let head = read_range(&path, 0, 10).await.expect("应该能读");
        assert_eq!(head.len(), 10);
        let tail = read_range(&path, 90, 10).await.expect("应该能读");
        assert_eq!(tail.len(), 10);
        assert!(read_range(&path, 95, 10).await.is_err(), "越过末尾要报错");
    }
}
