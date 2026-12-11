//! 真实落盘的 [`MediaSink`] 实现（`11§6.1`）。
//!
//! 录制侧（`crates/capture/src/writer.rs`）的分片写出线程通过 [`MediaSink`]
//! trait 调用本实现：init 段走 [`MediaSink::init`]，分片走 [`MediaSink::write`]，
//! 收尾走 [`MediaSink::finalize`]。此前的缺口是 trait 零生产消费——本模块把
//! 抽象接回真实写盘路径，同时保留具体实现的顺序写 / 零拷贝优势：
//!
//! - [`BufWriter`] 聚合小块写，写线程按既有节奏显式 flush；
//! - [`Chunk::into_bytes`] 直接取走分片 `Vec<u8>`，不额外拷贝。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::{Artifact, Chunk, MediaSink, SinkError};

/// 文件落盘 sink：把媒体分片顺序写进一个文件。
///
/// 索引 `.idx`、进度账本、tfdt 补丁仍由 capture 的写线程负责；本实现只管
/// 媒体字节的顺序写出与收尾时的 `flush + sync_all`。
pub struct FileSink {
    inner: BufWriter<File>,
    path: PathBuf,
    init: Option<Vec<u8>>,
    bytes: u64,
    chunks: u64,
}

impl FileSink {
    /// 创建（或截断）目标文件并构造 sink。
    pub fn new(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path)?;
        Ok(Self::from_file(file, path))
    }

    /// 由已打开的文件句柄构造（测试 / 需要自定义打开方式时用）。
    pub fn from_file(file: File, path: PathBuf) -> Self {
        Self {
            inner: BufWriter::with_capacity(crate::writer::WRITE_BUF_BYTES, file),
            path,
            init: None,
            bytes: 0,
            chunks: 0,
        }
    }

    /// 显式 flush（写线程按 `SESSION_FLUSH_EVERY` / 字节阈值调用）。
    ///
    /// 不属于 [`MediaSink`] trait：trait 只描述「写什么」，flush 节奏是
    /// 写线程的会话策略（避免每片 fsync 打满 IOPS）。
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }

    /// 已写入字节数。
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }
}

impl MediaSink for FileSink {
    fn init(&mut self, init: &[u8]) -> Result<(), SinkError> {
        match &self.init {
            Some(existing) if existing == init => return Ok(()),
            Some(existing) => {
                return Err(SinkError::InitConflict {
                    existing: existing.len(),
                    incoming: init.len(),
                });
            }
            None => {}
        }
        self.inner
            .write_all(init)
            .map_err(|e| SinkError::Io(e.to_string()))?;
        self.init = Some(init.to_vec());
        self.bytes = self.bytes.saturating_add(init.len() as u64);
        self.chunks = self.chunks.saturating_add(1);
        Ok(())
    }

    fn write(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        // into_bytes 取走所有权：分片从下载到落盘只经过一次所有权转移。
        let bytes = chunk.into_bytes();
        self.inner
            .write_all(&bytes)
            .map_err(|e| SinkError::Io(e.to_string()))?;
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        self.chunks = self.chunks.saturating_add(1);
        Ok(())
    }

    fn finalize(mut self: Box<Self>) -> Result<Artifact, SinkError> {
        self.inner
            .flush()
            .map_err(|e| SinkError::Io(e.to_string()))?;
        self.inner
            .get_ref()
            .sync_all()
            .map_err(|e| SinkError::Io(e.to_string()))?;
        Ok(Artifact {
            path: self.path.to_string_lossy().into_owned(),
            bytes: self.bytes,
            chunks: self.chunks,
            truncated: false,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "vigilrec-sink-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn file_sink_writes_through_media_sink_trait() {
        let path = temp_path("write");
        let mut sink = FileSink::new(&path).unwrap();
        MediaSink::init(&mut sink, b"init-bytes").unwrap();
        MediaSink::init(&mut sink, b"init-bytes").unwrap(); // 重复 init 幂等
        MediaSink::write(&mut sink, Chunk::Fragment(vec![1, 2, 3])).unwrap();
        let artifact = MediaSink::finalize(Box::new(sink)).unwrap();

        let data = std::fs::read(&path).unwrap();
        assert_eq!(data, b"init-bytes\x01\x02\x03");
        assert_eq!(artifact.bytes, 13);
        assert_eq!(artifact.chunks, 2, "重复 init 不计入 chunk 数");
        assert_eq!(artifact.path, path.to_string_lossy());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_sink_rejects_conflicting_init() {
        let path = temp_path("conflict");
        let mut sink = FileSink::new(&path).unwrap();
        MediaSink::init(&mut sink, b"aaa").unwrap();
        assert!(matches!(
            MediaSink::init(&mut sink, b"bbbb"),
            Err(SinkError::InitConflict {
                existing: 3,
                incoming: 4
            })
        ));
        let _ = std::fs::remove_file(&path);
    }
}
