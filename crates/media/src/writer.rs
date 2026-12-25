//! 单写线程落盘（对齐 `docs/3-专题/18-分片落盘与转移.md` §2 / §3）。
//!
//! # 为什么必须是专用 OS 线程
//!
//! 写盘是**阻塞**操作，而且必须**严格有序**。放进 tokio 任务里有两个坑：
//!
//! - `spawn_blocking` 的线程池有上限（默认 512），每个房间占一个写线程时房间数
//!   一多就排队，写盘延迟直接反馈成内存积压；
//! - 就算用 `spawn_blocking`，多个任务并发写同一个文件仍要自己加锁排序，等于把
//!   顺序问题推到锁竞争里。
//!
//! 所以每房间一条专用 `std::thread` + 独占文件句柄，异步侧只管 `try_send`。
//!
//! # 一个会话一个文件
//!
//! staging 里**不是**「一个分片一个文件」，而是**一个会话一个 `<stem>.mp4|flv`**，
//! 分片顺序追加进去，同时在 `<stem>.idx` 里每片记一行 [`FragmentMeta`]。
//! 归档时就是一个完整文件，而不是几百个小文件拼装。
//!
//! `.idx` 是「文件内分片定位表」，不是分片文件本身——恢复时按索引行数与
//! `offset+len <= 媒体长度` 统计有效片数（见 `capture::recover`）。
//!
//! # 队列满 = 本轮停
//!
//! `try_send` 返回 `false` 时调用方**本轮停、下轮重试**，绝不阻塞 async runtime。
//! 这条是背压的唯一出口：写盘跟不上时宁可丢一拍轮询，也不能把分片堆在内存里。
//!
//! # fsync 只在收尾
//!
//! 录制中每片 fsync 会把磁盘 IOPS 打满（24h 连录几万片），所以只在
//! [`SessionWriter::finish`] 做一次 `flush + sync_all`。

use std::fs::File;
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::chunk::{Artifact, Chunk, MediaSink, SinkError};
use crate::fmp4::{patch_tfdt_with_scales, track_scales, TrackScale};
use crate::sink::FileSink;

/// 写线程对 sink 的额外要求：flush 节奏是会话策略（见文件头「fsync 只在收尾」），
/// 不属于 [`MediaSink`] trait。媒体字节的写入 / 收尾一律走 trait。
trait WriterSink: MediaSink {
    fn flush_buf(&mut self) -> std::io::Result<()>;
}

impl WriterSink for FileSink {
    fn flush_buf(&mut self) -> std::io::Result<()> {
        FileSink::flush(self)
    }
}

/// `BufWriter` 容量（1 MiB）。
pub const WRITE_BUF_BYTES: usize = 1 << 20;
/// 每写这么多片 flush 一次。
pub const SESSION_FLUSH_EVERY: u32 = 10;
/// raw writer（FLV）按此字节数落一次会话进度。
pub const RAW_SESSION_FLUSH_BYTES: u64 = 4 << 20;
/// 有界队列容量。
pub const WRITE_QUEUE_CAP: usize = 256;

/// 分片在文件内的定位记录（`.idx` 一行一条）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FragmentMeta {
    /// 分片序号。
    pub seq: u64,
    /// 文件内起始偏移。
    pub offset: u64,
    /// 字节长度。
    pub len: u64,
    /// tfdt 起点（秒），未打补丁为 `None`。
    pub base_time: Option<f64>,
    /// 是否成功打了 tfdt 补丁。
    pub tfdt_patched: bool,
    /// 该片首帧在**清单时间轴**上的累计位置（毫秒）。
    ///
    /// 由录制侧算好随 [`Fragment`] 带进来：HLS 按 `#EXTINF` 累加、缺失序号按
    /// `#EXT-X-TARGETDURATION` 补；无清单协议（FLV/RTMP/Agora）为 `None`。
    /// 合并侧优先用它算 `preserved` 偏移（`docs/03` §4.0），比墙钟跨度可靠
    /// （系统时钟回拨时墙钟会算出负跨度）。
    ///
    /// **旧台账没有这一行字段**：`serde(default)` 读出 `None`，不迁移、不报错。
    #[serde(default)]
    pub timeline_start_ms: Option<u64>,
}

impl FragmentMeta {
    /// 结束偏移。
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }

    /// 在 `media_len` 长度下是否完整（恢复时判有效片用）。
    pub fn is_intact(&self, media_len: u64) -> bool {
        self.len > 0 && self.end() <= media_len
    }
}

/// 分片种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentKind {
    /// 初始化段（`EXT-X-MAP`），不占时长。
    Init,
    /// 媒体分片。
    Media,
}

/// 待落盘的一个分片。
#[derive(Debug, Clone)]
pub struct Fragment {
    /// 序号。
    pub seq: u64,
    /// 时长（毫秒），`Init` 段为 0。
    pub duration_ms: u64,
    /// 种类。
    pub kind: FragmentKind,
    /// 该片首帧在清单时间轴上的累计位置（毫秒）；无清单协议为 `None`。
    pub timeline_start_ms: Option<u64>,
    /// 字节。
    pub bytes: Vec<u8>,
}

impl Fragment {
    /// 媒体分片。
    pub fn media(seq: u64, duration_ms: u64, bytes: Vec<u8>) -> Self {
        Self {
            seq,
            duration_ms,
            kind: FragmentKind::Media,
            timeline_start_ms: None,
            bytes,
        }
    }

    /// 初始化段。
    pub fn init(seq: u64, bytes: Vec<u8>) -> Self {
        Self {
            seq,
            duration_ms: 0,
            kind: FragmentKind::Init,
            timeline_start_ms: None,
            bytes,
        }
    }

    /// 带上清单累计位置（HLS 会话写盘时填，其它协议留 `None`）。
    pub fn with_timeline_start_ms(mut self, ms: Option<u64>) -> Self {
        self.timeline_start_ms = ms;
        self
    }

    /// 字节数。
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// 是否空。
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// 进度快照（无锁上报）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterProgress {
    /// 已写字节。
    pub bytes: u64,
    /// 已写分片数。
    pub fragments: u64,
    /// 已知缺口数（由上层喂）。
    pub gaps: u64,
    /// 已写时长（毫秒）。
    pub duration_ms: u64,
}

/// 无锁进度账本。
#[derive(Debug, Default)]
pub struct ProgressCounters {
    bytes: AtomicU64,
    fragments: AtomicU64,
    gaps: AtomicU64,
    duration_ms: AtomicU64,
}

impl ProgressCounters {
    /// 快照。
    pub fn snapshot(&self) -> WriterProgress {
        WriterProgress {
            bytes: self.bytes.load(Ordering::Relaxed),
            fragments: self.fragments.load(Ordering::Relaxed),
            gaps: self.gaps.load(Ordering::Relaxed),
            duration_ms: self.duration_ms.load(Ordering::Relaxed),
        }
    }

    /// 累加缺口（上层喂，写线程不管）。
    pub fn add_gap(&self, n: u64) {
        self.gaps.fetch_add(n, Ordering::Relaxed);
    }
}

/// 写线程配置。
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// 媒体文件路径。
    pub media_path: PathBuf,
    /// 索引文件路径。
    pub index_path: PathBuf,
    /// 是否对 fMP4 分片打 tfdt 补丁（FLV 必须关）。
    pub patch_tfdt: bool,
    /// 队列容量。
    pub queue_cap: usize,
}

impl WriterConfig {
    /// 由媒体路径推导索引路径（`<stem>.mp4` → `<stem>.idx`）。
    pub fn new(media_path: impl Into<PathBuf>) -> Self {
        let media_path = media_path.into();
        let index_path = vigilrec_config::paths::index_path(&media_path);
        Self {
            media_path,
            index_path,
            patch_tfdt: true,
            queue_cap: WRITE_QUEUE_CAP,
        }
    }

    /// 关闭 tfdt 补丁（FLV/raw 落盘）。
    pub fn without_tfdt_patch(mut self) -> Self {
        self.patch_tfdt = false;
        self
    }

    /// 覆盖队列容量。
    pub fn with_queue_cap(mut self, cap: usize) -> Self {
        self.queue_cap = cap.max(1);
        self
    }
}

/// 写线程句柄。
///
/// 掉落时**不会**自动收尾（录制核显式调 [`Self::finish`]），避免 `?` 提前返回
/// 时把半截文件当成品。
pub struct SessionWriter {
    tx: Option<tokio::sync::mpsc::Sender<Fragment>>,
    progress: Arc<ProgressCounters>,
    error: Arc<Mutex<Option<String>>>,
    finished: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<WriteSummary>>,
    meta: Arc<Mutex<Vec<FragmentMeta>>>,
}

/// 收尾结论。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteSummary {
    /// 写入字节。
    pub bytes: u64,
    /// 写入分片数。
    pub fragments: u64,
    /// 累计时长（毫秒）。
    pub duration_ms: u64,
    /// 打上 tfdt 补丁的分片数。
    pub tfdt_patched: u64,
    /// 收尾时是否有未落盘的残留。
    pub truncated: bool,
}

/// 短暂阻塞等待：multi-thread tokio runtime 下用 `block_in_place`（调度器会把
/// 当前 worker 转成阻塞线程并补一个 worker，别的任务照跑）；同步调用（测试、
/// 无 runtime）或 current-thread runtime 退回普通 sleep。
fn blocking_sleep(d: std::time::Duration) {
    let multi = tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi {
        tokio::task::block_in_place(|| std::thread::sleep(d));
        return;
    }
    std::thread::sleep(d);
}

/// `join.join()` 的 async 友好版：等写线程 flush + sync_all 的期间同
/// [`blocking_sleep`]，不占死 tokio worker。
fn blocking_join(join: std::thread::JoinHandle<WriteSummary>) -> Option<WriteSummary> {
    let multi = tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi {
        return tokio::task::block_in_place(|| join.join().ok());
    }
    join.join().ok()
}

impl SessionWriter {
    /// 启动写线程。
    ///
    /// 媒体与 `.idx` 文件都延迟到首个分片真正写出时才创建：录制开始前或
    /// 首片被闸门拦下时不会在 staging 留下 0 字节空壳（文件出现即已有内容）。
    pub fn spawn(cfg: WriterConfig) -> std::io::Result<Self> {
        if let Some(parent) = cfg.media_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let media = LazyFileSink::new(cfg.media_path.clone());

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Fragment>(cfg.queue_cap);
        let progress = Arc::new(ProgressCounters::default());
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let meta: Arc<Mutex<Vec<FragmentMeta>>> = Arc::new(Mutex::new(Vec::new()));

        let p = progress.clone();
        let e = error.clone();
        let f = finished.clone();
        let m = meta.clone();
        let join = std::thread::Builder::new()
            .name(format!("vigilrec-writer-{}", cfg.media_path.display()))
            .spawn(move || run_writer(cfg, media, &mut rx, p, e, f, m))?;

        Ok(Self {
            tx: Some(tx),
            progress,
            error,
            finished,
            join: Some(join),
            meta,
        })
    }

    /// 入队一个分片。
    ///
    /// 返回 `false` 表示**队列满或写线程已死**，调用方本轮应停、下轮重试。
    /// 写线程出错时会先把真实原因记进 `error`，[`Self::take_error`] 能取到。
    pub fn try_send(&self, frag: Fragment) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        match tx.try_send(frag) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => false,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// 带背压入队：队列满时短暂重试，仍满才返回 `false`。
    ///
    /// FLV 直播在读流停滞/重连后会一次涌入几秒的 tag（实测 7s 停滞 → 500+ 个
    /// tag），超过 [`WRITE_QUEUE_CAP`]。此时直接丢弃会扔到视频关键帧，产出
    /// 黑屏/无声的归档片（质量检查报「连续黑屏 / 连续静音」）。这里最多等
    /// `wait_ms` 毫秒，让读循环对上游施加背压；写线程正常时几毫秒就能排空。
    pub fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        let deadline = vigilrec_config::clock::mono() + std::time::Duration::from_millis(wait_ms);
        let mut frag = frag;
        loop {
            match tx.try_send(frag) {
                Ok(()) => return true,
                Err(tokio::sync::mpsc::error::TrySendError::Full(f)) => {
                    if vigilrec_config::clock::mono() >= deadline {
                        return false;
                    }
                    frag = f;
                    blocking_sleep(std::time::Duration::from_millis(1));
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
            }
        }
    }

    /// 进度快照。
    pub fn progress(&self) -> WriterProgress {
        self.progress.snapshot()
    }

    /// 进度账本句柄。
    ///
    /// 写线程把计数放在 `Arc<ProgressCounters>` 里，克隆一份句柄就能在录制期间
    /// 从别的任务按秒快照，不用抢占 `SessionWriter` 的独占引用（runner 已经把
    /// writer 拿走了）。前端「正在录制/已录制」两列就是靠它实时取数。
    pub fn progress_handle(&self) -> Arc<ProgressCounters> {
        self.progress.clone()
    }

    /// 取写线程错误（有则取走，返回真实原因而非笼统的 Closed）。
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().take()
    }

    /// 是否已收尾。
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// 已写分片的定位记录（克隆）。
    pub fn fragments(&self) -> Vec<FragmentMeta> {
        self.meta.lock().clone()
    }

    /// 收尾：关通道 → 等线程 flush + sync → 返回结论。
    ///
    /// 必须显式调用：写线程只在所有发送端 drop 后才退出，而收尾的
    /// `flush + sync_all` 就在退出路径上。靠 `Drop` 自动做的话，`?` 提前返回时
    /// 会把「线程还在写」和「文件已交给上层归档」叠在一起。
    ///
    /// 重复调用返回 `None`。
    pub fn finish(mut self) -> Option<WriteSummary> {
        // 先关发送端：线程的 `blocking_recv` 返回 None 才会走到收尾
        self.tx = None;
        let join = self.join.take()?;
        blocking_join(join)
    }

    /// 放弃收尾：丢弃队列里未写的分片，线程照常收尾（文件仍是合法前缀）。
    ///
    /// 用于「本 part 判为无效、上层要删文件」的场景——先让线程退出避免与删除抢句柄。
    pub fn abandon(mut self) -> Option<WriteSummary> {
        self.tx = None;
        let join = self.join.take()?;
        blocking_join(join)
    }
}

/// 写线程主体。
///
/// 参数多是有意的：这里刻意不把 `progress` / `error` / `finished` / `meta` 收进
/// 结构体——它们各自的 `Arc` 与 `SessionWriter` 里那几份是**同一个**，收进结构体
/// 后读者会以为线程持有一份独立状态。
/// 延迟创建媒体文件：直到第一个分片写入时才 `File::create`。
///
/// 这样 SessionWriter::spawn 本身不会在 staging 留 0 字节空壳；首片被音轨/
/// 容器闸门拦截时直接没有文件，文件一旦出现必然已有真实媒体字节。
struct LazyFileSink {
    path: PathBuf,
    inner: Option<FileSink>,
}

impl LazyFileSink {
    fn new(path: PathBuf) -> Self {
        Self { path, inner: None }
    }

    fn ensure(&mut self) -> std::io::Result<&mut FileSink> {
        if self.inner.is_none() {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            self.inner = Some(FileSink::new(&self.path)?);
        }
        Ok(self.inner.as_mut().expect("inner just created"))
    }
}

impl MediaSink for LazyFileSink {
    fn init(&mut self, init: &[u8]) -> Result<(), SinkError> {
        self.ensure()
            .map_err(|e| SinkError::Io(e.to_string()))?
            .init(init)
    }

    fn write(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        self.ensure()
            .map_err(|e| SinkError::Io(e.to_string()))?
            .write(chunk)
    }

    fn finalize(self: Box<Self>) -> Result<Artifact, SinkError> {
        match self.inner {
            Some(inner) => Box::new(inner).finalize(),
            None => Ok(Artifact {
                path: self.path.to_string_lossy().into_owned(),
                bytes: 0,
                chunks: 0,
                truncated: false,
            }),
        }
    }
}

impl WriterSink for LazyFileSink {
    fn flush_buf(&mut self) -> std::io::Result<()> {
        match self.inner.as_mut() {
            Some(inner) => inner.flush(),
            None => Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer<S: WriterSink>(
    cfg: WriterConfig,
    sink: S,
    rx: &mut tokio::sync::mpsc::Receiver<Fragment>,
    progress: Arc<ProgressCounters>,
    error: Arc<Mutex<Option<String>>>,
    finished: Arc<AtomicBool>,
    meta_out: Arc<Mutex<Vec<FragmentMeta>>>,
) -> WriteSummary {
    let mut sink = sink;
    let mut idx: Option<BufWriter<File>> = None;
    let mut summary = WriteSummary::default();
    let mut offset = 0u64;
    let mut since_flush = 0u32;
    let mut scales: Vec<TrackScale> = Vec::new();
    let mut last_flush_bytes = 0u64;

    while let Some(mut frag) = rx.blocking_recv() {
        if frag.kind == FragmentKind::Init {
            // 新 init 到：重解析 track scales（分片只有 moof，scales 必须来自 init）
            let found = track_scales(&frag.bytes);
            if !found.is_empty() {
                scales = found;
            }
        }

        let mut base_time = None;
        let mut patched = false;
        if cfg.patch_tfdt && frag.kind == FragmentKind::Media && !scales.is_empty() {
            // 用「已写时长」作 tfdt 起点：源侧 tfdt 不可信（CDN 重发/重基线会错乱），
            // EXTINF 推导的累计轴才是合并端唯一可信时间基准
            let offset_secs = summary.duration_ms as f64 / 1000.0;
            if patch_tfdt_with_scales(&mut frag.bytes, offset_secs, &scales).is_ok() {
                patched = true;
                base_time = Some(offset_secs);
            }
        }

        let len = frag.bytes.len() as u64;
        // 真实分片写出路径：媒体字节经 MediaSink trait 落盘。Vec<u8> 所有权直接
        // 交给 Chunk，由具体实现 into_bytes 取走，不额外拷贝；索引仍由写线程写。
        let chunk = match frag.kind {
            FragmentKind::Init => Chunk::Init(std::mem::take(&mut frag.bytes)),
            FragmentKind::Media => Chunk::Fragment(std::mem::take(&mut frag.bytes)),
        };
        if let Err(e) = MediaSink::write(&mut sink, chunk) {
            *error.lock() = Some(format!("写媒体失败: {e}"));
            summary.truncated = true;
            break;
        }

        let record = FragmentMeta {
            seq: frag.seq,
            offset,
            len,
            base_time,
            tfdt_patched: patched,
            timeline_start_ms: frag.timeline_start_ms,
        };
        // `.idx` 延迟到首个分片写入时创建：每片一行 JSON，不允许 0 字节占位。
        if idx.is_none() {
            match File::create(&cfg.index_path) {
                Ok(file) => idx = Some(BufWriter::with_capacity(64 * 1024, file)),
                Err(e) => {
                    *error.lock() = Some(format!("创建索引失败: {e}"));
                    summary.truncated = true;
                    break;
                }
            }
        }
        let idx_writer = idx.as_mut().expect("index just created");
        if let Err(e) = serde_json::to_writer(&mut *idx_writer, &record) {
            *error.lock() = Some(format!("写索引失败: {e}"));
            summary.truncated = true;
            break;
        }
        if let Err(e) = idx_writer.write_all(b"\n") {
            *error.lock() = Some(format!("写索引失败: {e}"));
            summary.truncated = true;
            break;
        }
        meta_out.lock().push(record);

        offset = offset.saturating_add(len);
        summary.bytes = offset;
        summary.fragments = summary.fragments.saturating_add(1);
        if patched {
            summary.tfdt_patched = summary.tfdt_patched.saturating_add(1);
        }
        if frag.kind == FragmentKind::Media {
            summary.duration_ms = summary.duration_ms.saturating_add(frag.duration_ms);
        }

        progress.bytes.store(offset, Ordering::Relaxed);
        progress
            .fragments
            .store(summary.fragments, Ordering::Relaxed);
        progress
            .duration_ms
            .store(summary.duration_ms, Ordering::Relaxed);

        since_flush = since_flush.saturating_add(1);
        let raw_due = offset.saturating_sub(last_flush_bytes) >= RAW_SESSION_FLUSH_BYTES;
        if since_flush >= SESSION_FLUSH_EVERY || raw_due {
            if let Err(e) = sink.flush_buf() {
                *error.lock() = Some(format!("flush 媒体失败: {e}"));
                summary.truncated = true;
                break;
            }
            if let Some(idx) = idx.as_mut() {
                if let Err(e) = idx.flush() {
                    *error.lock() = Some(format!("flush 索引失败: {e}"));
                    summary.truncated = true;
                    break;
                }
            }
            since_flush = 0;
            last_flush_bytes = offset;
        }
    }

    // 收尾：MediaSink::finalize 内部 flush + sync_all（录制中不 fsync，只有这里一次）
    match MediaSink::finalize(Box::new(sink)) {
        Ok(artifact) => {
            // 以 sink 实际落盘字节为准回填，异常截断时仍保留上面已计的 offset。
            if artifact.bytes > 0 && !artifact.truncated {
                summary.bytes = summary.bytes.max(artifact.bytes);
            }
        }
        Err(e) => {
            *error.lock() = Some(format!("收尾 fsync 失败: {e}"));
            summary.truncated = true;
        }
    }
    if let Some(idx) = idx.as_mut() {
        if let Err(e) = idx.flush() {
            *error.lock() = Some(format!("收尾 flush 索引失败: {e}"));
            summary.truncated = true;
        }
    }
    finished.store(true, Ordering::Release);
    summary
}

/// 从 `.idx` 读全部记录（损坏的尾部行跳过，不整体失败）。
pub fn read_index(path: &Path) -> std::io::Result<Vec<FragmentMeta>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // 崩溃时最后一行可能只有半个 JSON：跳过而不是让整个索引读不出来
        if let Ok(m) = serde_json::from_str::<FragmentMeta>(line) {
            out.push(m);
        }
    }
    Ok(out)
}

/// 只读 `.idx` 的**第一条**记录（合并侧取 part 起点用）。
///
/// 用整份 [`read_index`] 去拿一个字段不合适：24h 单文件会话的台账有几万行、
/// 上 MB，而合并只需要 part 首片的位置。文件不存在返回 `Ok(None)`。
pub fn read_index_head(path: &Path) -> std::io::Result<Option<FragmentMeta>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // 半行 JSON（崩溃/正在写）按「没有台账」处理，不整体失败。
        return Ok(serde_json::from_str::<FragmentMeta>(line).ok());
    }
    Ok(None)
}

/// 按媒体实际长度统计有效分片数（恢复时用）。
pub fn count_intact(records: &[FragmentMeta], media_len: u64) -> usize {
    records.iter().filter(|r| r.is_intact(media_len)).count()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::chunk::{Artifact, SinkError};

    fn write_frags(path: &Path, frags: Vec<Fragment>) -> WriteSummary {
        let w = SessionWriter::spawn(WriterConfig::new(path).without_tfdt_patch()).unwrap();
        for f in frags {
            assert!(w.try_send(f), "队列不该满");
        }
        w.finish().unwrap()
    }

    #[test]
    fn writes_fragments_in_order_and_indexes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("a.mp4");
        let s = write_frags(
            &media,
            vec![
                Fragment::media(0, 2000, vec![1u8; 100]),
                Fragment::media(1, 2000, vec![2u8; 50]),
            ],
        );
        assert_eq!(s.bytes, 150);
        assert_eq!(s.fragments, 2);
        assert_eq!(s.duration_ms, 4000);
        assert!(!s.truncated);

        let data = std::fs::read(&media).unwrap();
        assert_eq!(data.len(), 150);
        assert_eq!(&data[..100], &vec![1u8; 100][..]);
        assert_eq!(&data[100..], &vec![2u8; 50][..]);

        let idx = read_index(&media.with_extension("idx")).unwrap();
        assert_eq!(idx.len(), 2);
        assert_eq!(idx[0].offset, 0);
        assert_eq!(idx[0].len, 100);
        assert_eq!(idx[1].offset, 100);
        assert_eq!(idx[1].len, 50);
        assert_eq!(idx[1].end(), 150);
    }

    #[test]
    fn init_fragment_does_not_advance_duration() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("b.mp4");
        let s = write_frags(
            &media,
            vec![
                Fragment::init(0, vec![0u8; 32]),
                Fragment::media(1, 2000, vec![1u8; 10]),
            ],
        );
        assert_eq!(s.duration_ms, 2000, "init 不占时长");
        assert_eq!(s.fragments, 2);
    }

    #[test]
    fn spawn_defers_media_and_index_until_first_fragment() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("a.mp4");
        let index = media.with_extension("idx");
        let w = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        assert!(!media.exists(), "spawn 不应创建 0 字节媒体空壳");
        assert!(!index.exists(), "spawn 不应创建 0 字节索引空壳");
        w.finish().unwrap();
        assert!(!media.exists() && !index.exists(), "零分片不得留下任何文件");

        let w = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        assert!(w.try_send(Fragment::media(0, 1000, vec![1u8; 4])));
        w.finish().unwrap();
        assert!(
            media.exists() && index.exists(),
            "首片写出时两个文件一起创建"
        );
    }

    #[test]
    fn progress_is_visible_before_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("c.mp4");
        let w = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        w.try_send(Fragment::media(0, 2000, vec![9u8; 400]));
        // 等写线程消化
        for _ in 0..200 {
            if w.progress().bytes == 400 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let p = w.progress();
        assert_eq!(p.bytes, 400);
        assert_eq!(p.fragments, 1);
        assert_eq!(p.duration_ms, 2000);
        w.finish().unwrap();
    }

    #[test]
    fn queue_full_is_reported_not_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("d.mp4");
        let w = SessionWriter::spawn(
            WriterConfig::new(&media)
                .without_tfdt_patch()
                .with_queue_cap(1),
        )
        .unwrap();
        // 第一片进队列；第二片写线程可能已消化，所以循环塞到满为止
        let mut accepted = 0;
        let mut rejected = 0;
        for i in 0..1000 {
            if w.try_send(Fragment::media(i, 10, vec![0u8; 8])) {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
        assert!(accepted > 0);
        // 关键：队列满时 try_send 立即返回 false，不阻塞
        assert!(rejected > 0, "容量 1 的队列不可能全收下 1000 片");
        w.finish();
    }

    #[test]
    fn index_survives_truncated_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("e.idx");
        std::fs::write(
            &path,
            "{\"seq\":0,\"offset\":0,\"len\":10,\"base_time\":null,\"tfdt_patched\":false}\n{\"seq\":1,\"off",
        )
        .unwrap();
        let idx = read_index(&path).unwrap();
        assert_eq!(idx.len(), 1, "半个 JSON 行被跳过，前面的记录保留");
    }

    #[test]
    fn missing_index_is_empty_not_error() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = read_index(&tmp.path().join("nope.idx")).unwrap();
        assert!(idx.is_empty());
    }

    /// 清单累计位置落 `.idx` 并读得回；旧台账（无该字段）读成 `None`、不报错。
    #[test]
    fn index_timeline_start_ms_round_trips_and_old_lines_read_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("t.mp4");
        let w = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        assert!(w.try_send(Fragment::media(0, 2000, vec![1u8; 8]).with_timeline_start_ms(Some(0))));
        assert!(
            w.try_send(Fragment::media(1, 2000, vec![2u8; 8]).with_timeline_start_ms(Some(4_000)))
        );
        w.finish().unwrap();

        let index = media.with_extension("idx");
        let idx = read_index(&index).unwrap();
        assert_eq!(idx[0].timeline_start_ms, Some(0));
        assert_eq!(idx[1].timeline_start_ms, Some(4_000));
        assert_eq!(
            read_index_head(&index).unwrap().unwrap().timeline_start_ms,
            Some(0),
            "合并侧只读首行（part 起点）"
        );

        // 改动前写下的台账行没有该字段：读成 None，不迁移、不报错。
        let old = tmp.path().join("old.idx");
        std::fs::write(
            &old,
            "{\"seq\":0,\"offset\":0,\"len\":8,\"base_time\":null,\"tfdt_patched\":false}\n",
        )
        .unwrap();
        assert_eq!(read_index(&old).unwrap()[0].timeline_start_ms, None);
        assert_eq!(
            read_index_head(&old).unwrap().unwrap().timeline_start_ms,
            None
        );
        assert!(read_index_head(&tmp.path().join("nope.idx"))
            .unwrap()
            .is_none());

        // fMP4 会话的首行是 init（自身没有媒体时间，带紧随媒体片的同一位置）：
        // 读首行仍能拿到 part 起点。
        let fmp4 = tmp.path().join("i.mp4");
        let w = SessionWriter::spawn(WriterConfig::new(&fmp4).without_tfdt_patch()).unwrap();
        assert!(w.try_send(Fragment::init(0, vec![9u8; 4]).with_timeline_start_ms(Some(7_000))));
        assert!(
            w.try_send(Fragment::media(0, 2000, vec![1u8; 8]).with_timeline_start_ms(Some(7_000)))
        );
        w.finish().unwrap();
        assert_eq!(
            read_index_head(&fmp4.with_extension("idx"))
                .unwrap()
                .unwrap()
                .timeline_start_ms,
            Some(7_000)
        );
    }

    #[test]
    fn count_intact_excludes_short_tail() {
        let records = vec![
            FragmentMeta {
                seq: 0,
                offset: 0,
                len: 100,
                base_time: None,
                tfdt_patched: false,
                timeline_start_ms: None,
            },
            FragmentMeta {
                seq: 1,
                offset: 100,
                len: 100,
                base_time: None,
                tfdt_patched: false,
                timeline_start_ms: None,
            },
        ];
        assert_eq!(count_intact(&records, 200), 2);
        assert_eq!(count_intact(&records, 150), 1, "尾部被截掉的分片不算");
        assert_eq!(count_intact(&records, 0), 0);
    }

    #[test]
    fn zero_len_fragment_is_not_intact() {
        let m = FragmentMeta {
            seq: 0,
            offset: 0,
            len: 0,
            base_time: None,
            tfdt_patched: false,
            timeline_start_ms: None,
        };
        assert!(!m.is_intact(0));
    }

    #[test]
    fn index_path_is_derived_from_media() {
        let c = WriterConfig::new("/tmp/x/room_20260101_120000.mp4");
        assert_eq!(
            c.index_path,
            PathBuf::from("/tmp/x/room_20260101_120000.idx")
        );
    }

    #[test]
    fn creates_parent_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("deep/nest/f.mp4");
        let w = SessionWriter::spawn(WriterConfig::new(&media).without_tfdt_patch()).unwrap();
        w.try_send(Fragment::media(0, 1000, vec![1u8; 4]));
        w.finish().unwrap();
        assert!(media.exists());
    }

    /// 记录型 sink：证明真实写盘路径确实经过 MediaSink trait，而不是直接写具体 writer。
    #[derive(Default)]
    struct RecordingSink {
        seen: Arc<Mutex<Vec<Vec<u8>>>>,
        finalized: Arc<AtomicBool>,
    }

    impl MediaSink for RecordingSink {
        fn init(&mut self, init: &[u8]) -> Result<(), SinkError> {
            self.seen.lock().push(init.to_vec());
            Ok(())
        }
        fn write(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.seen.lock().push(chunk.into_bytes());
            Ok(())
        }
        fn finalize(self: Box<Self>) -> Result<Artifact, SinkError> {
            self.finalized.store(true, Ordering::Release);
            Ok(Artifact {
                path: String::new(),
                bytes: 0,
                chunks: 0,
                truncated: false,
            })
        }
    }

    impl WriterSink for RecordingSink {
        fn flush_buf(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn real_write_path_uses_media_sink_trait() {
        let tmp = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let finalized = Arc::new(AtomicBool::new(false));
        let sink = RecordingSink {
            seen: seen.clone(),
            finalized: finalized.clone(),
        };

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Fragment>(16);
        let progress = Arc::new(ProgressCounters::default());
        let error = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let meta = Arc::new(Mutex::new(Vec::new()));
        let cfg = WriterConfig::new(tmp.path().join("spy.mp4")).without_tfdt_patch();

        let handle = std::thread::spawn(move || {
            run_writer(cfg, sink, &mut rx, progress, error, finished, meta)
        });

        tx.try_send(Fragment::init(0, vec![0xAA; 4])).unwrap();
        tx.try_send(Fragment::media(1, 1000, vec![0xBB; 6]))
            .unwrap();
        drop(tx);
        let summary = handle.join().unwrap();

        assert_eq!(summary.fragments, 2);
        assert_eq!(summary.bytes, 10);
        let seen = seen.lock();
        assert_eq!(seen.len(), 2, "每片都经 MediaSink::write 落到 sink");
        assert_eq!(seen[0], vec![0xAA; 4]);
        assert_eq!(seen[1], vec![0xBB; 6]);
        assert!(
            finalized.load(Ordering::Acquire),
            "收尾经 MediaSink::finalize"
        );
    }
}
