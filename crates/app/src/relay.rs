//! 转发（relay）：把 HLS 直播转成 HTTP-FLV 实时转推。
//!
//! 契约见 `docs/2-分层设计/16-L7接入层.md` §12.2 / §12.6b。
//!
//! ## 链路
//!
//! `拉清单 → 下分片 → ffmpeg(-c copy) → FLV 字节流 → 按标签边界重切 → 广播`
//!
//! ## 为什么每房间一个 worker 而不是全局一个
//!
//! converter 是**有状态**的：ffmpeg 从第一个分片起连续输出 FLV 标签流，
//! 时间戳、GOP、编码器状态全在进程内。一个全局 converter 喂多个房间等于把
//! 多路流拼进同一个 FLV，播放器只会看到画面乱跳。
//!
//! ## 为什么 converter 要 `-probesize 32 -analyzeduration 0`
//!
//! 转推的首帧延迟直接由探测决定。默认 ffmpeg 要攒几秒数据才认得出封装，
//! 转推场景里输入是已知的 fMP4/TS 分片拼接，不需要探测——把两个值压到最小
//! 可以省掉这几秒。
//!
//! ## 双看门狗
//!
//! - **喂流停滞**（[`FEED_STALL_SECS`]）：清单冻结（URL 签名过期后 CDN 继续
//!   回旧清单）或分片持续失败被「标记跳过」吞掉，`had_new` 恒为 false 而
//!   失败计数永不增长——会话看着健康，实际再也不产流。
//! - **输出停滞**（[`OUTPUT_STALL_SECS`]）：最近仍在喂入但 converter stdout
//!   静默超阈 = ffmpeg 停摆（或停止消费 stdin 造成反压死锁）。刷新上游救不
//!   回来，只能结束会话让客户端重连拉起新 worker。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use parking_lot::{Mutex, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};

use vigilrec_capture::relay::{FlvChunker, RelayBuffer};
use vigilrec_capture::{
    CancelFlag, DownloadJob, DownloadRateLimiter, HttpPlaylistSource, HttpSegmentFetcher,
    PlaylistSource, SegmentFetcher, SegmentOutcome,
};
use vigilrec_net::HttpClient;
use vigilrec_sources::{StreamPlan, VariantPolicy};

/// 喂流停滞阈值（秒）。
pub const FEED_STALL_SECS: u64 = 30;
/// converter 输出停滞阈值（秒）。
pub const OUTPUT_STALL_SECS: u64 = 20;
/// 喂流停滞时最多重建几次上游。
pub const STALL_REFRESH_TRIES: u32 = 2;
/// 无人订阅超过这个秒数就停 worker。
pub const IDLE_STOP_SECS: u64 = 20;
/// 广播通道容量（条）。每条是一个完整 FLV 元素，2048 条约覆盖 10 秒窗口。
///
/// `Arc` 共享实际字节，内存开销远低于「256 个 64KB 任意切块」。
pub const BROADCAST_CAPACITY: usize = 2048;
/// 清单轮询间隔（毫秒）。
pub const PLAYLIST_POLL_MS: u64 = 1_000;
/// 看门狗检查间隔（毫秒）。
pub const WATCHDOG_TICK_MS: u64 = 1_000;
/// 分片下载并发上限。
pub const SEGMENT_CONCURRENCY: usize = 4;

/// 一个广播块（完整 FLV 元素）。
pub type Chunk = Arc<Vec<u8>>;

/// 会话状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayState {
    /// 正在连上游。
    Connecting,
    /// 正在转推。
    Live,
    /// 上游离线。
    Offline,
    /// 出错。
    Error(String),
}

impl RelayState {
    /// 状态名（面板与日志用）。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Offline => "offline",
            Self::Error(_) => "error",
        }
    }
}

/// 转发会话（每房间一个）。
struct Session {
    /// 会话 ID（单调递增）。旧会话的连接断开不能扣减新会话的计数。
    id: u64,
    /// 广播发送端。
    tx: broadcast::Sender<Chunk>,
    /// 预缓冲。
    buffer: RelayBuffer,
    /// 当前连接数。
    connections: usize,
    /// 最后活跃时刻。
    last_active: Instant,
    /// 停止信号。
    stop: mpsc::Sender<()>,
    /// 流状态。
    state: RelayState,
}

/// 全局转发会话管理器。
pub struct RelayManager {
    sessions: RwLock<BTreeMap<String, Session>>,
    next_id: AtomicU64,
}

impl Default for RelayManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次订阅的结果。
pub struct Subscription {
    /// 本次订阅所属会话 ID。
    pub session_id: u64,
    /// 广播接收端。
    pub rx: broadcast::Receiver<Chunk>,
    /// 订阅时刻的预缓冲快照（先全发出去，播放器立刻有数据可解码）。
    pub prebuffer: Vec<Chunk>,
    /// 仅当本次调用新建了会话时为 `Some`，调用方必须用它启动唯一 worker。
    pub new_worker: Option<NewWorker>,
}

/// 新会话需要启动 worker 所持有的通道端。
pub struct NewWorker {
    /// 停止信号接收端。
    pub stop_rx: mpsc::Receiver<()>,
}

impl RelayManager {
    /// 新建空管理器。
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// 订阅主播的转发流；会话不存在则在同一把写锁内创建并返回 worker 通道。
    ///
    /// 检查与创建在单次写锁内完成，因此同一房间的并发请求只会有一个拿到
    /// `new_worker`，也就只会启动一个 worker。
    pub fn subscribe(&self, room: &str) -> Subscription {
        let mut sessions = self.sessions.write();
        if let Some(s) = sessions.get_mut(room) {
            s.connections += 1;
            s.last_active = vigilrec_config::clock::mono();
            return Subscription {
                session_id: s.id,
                rx: s.tx.subscribe(),
                prebuffer: s.buffer.snapshot(),
                new_worker: None,
            };
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (stop, stop_rx) = mpsc::channel::<()>(1);
        let (tx, _) = broadcast::channel::<Chunk>(BROADCAST_CAPACITY);
        let rx = tx.subscribe();
        sessions.insert(
            room.to_string(),
            Session {
                id,
                tx: tx.clone(),
                buffer: RelayBuffer::new(),
                connections: 1,
                last_active: vigilrec_config::clock::mono(),
                stop,
                state: RelayState::Connecting,
            },
        );
        Subscription {
            session_id: id,
            rx,
            prebuffer: Vec::new(),
            new_worker: Some(NewWorker { stop_rx }),
        }
    }

    /// 减少连接计数（只在会话 ID 匹配时生效）。
    pub fn unsubscribe(&self, room: &str, session_id: u64) {
        let mut sessions = self.sessions.write();
        if let Some(s) = sessions.get_mut(room) {
            if s.id != session_id {
                return;
            }
            s.connections = s.connections.saturating_sub(1);
            if s.connections == 0 {
                s.last_active = vigilrec_config::clock::mono();
            }
        }
    }

    /// 会话是否已空闲（无连接且超时）。会话不存在或 ID 不匹配时返 `true`，
    /// 让旧 worker 尽快退出。
    pub fn is_idle(&self, room: &str, session_id: u64, idle_secs: u64) -> bool {
        let sessions = self.sessions.read();
        match sessions.get(room) {
            Some(s) if s.id == session_id => {
                s.connections == 0 && s.last_active.elapsed().as_secs() >= idle_secs
            }
            _ => true,
        }
    }

    /// 推一个完整元素进预缓冲并广播（只在会话 ID 匹配时生效）。
    pub fn push(&self, room: &str, session_id: u64, chunk: Chunk, keyframe: bool) {
        let mut sessions = self.sessions.write();
        let Some(s) = sessions.get_mut(room) else {
            return;
        };
        if s.id != session_id {
            return;
        }
        s.buffer.push(Arc::clone(&chunk), keyframe);
        // 发送失败只说明当前没有订阅者，不是错误
        let _ = s.tx.send(chunk);
    }

    /// 更新会话状态。
    pub fn set_state(&self, room: &str, session_id: u64, state: RelayState) {
        let mut sessions = self.sessions.write();
        let Some(s) = sessions.get_mut(room) else {
            return;
        };
        if s.id != session_id {
            return;
        }
        // 状态跃迁时清空预缓冲：旧状态的内容推给新连接只会让播放器先黑屏再跳
        if s.state != state {
            s.buffer.clear();
            s.state = state;
        }
    }

    /// 会话当前状态。
    pub fn state(&self, room: &str) -> Option<RelayState> {
        self.sessions.read().get(room).map(|s| s.state.clone())
    }

    /// 全部会话的 `(房间, 会话 ID, 连接数, 状态)`。
    pub fn sessions(&self) -> Vec<(String, u64, usize, RelayState)> {
        self.sessions
            .read()
            .iter()
            .map(|(k, s)| (k.clone(), s.id, s.connections, s.state.clone()))
            .collect()
    }

    /// 移除会话（worker 自己退出时调用，只在 ID 匹配时生效）。
    ///
    /// worker 退出后必须把会话摘掉：留着它，下一个订阅拿到的是同一个会话
    /// 的广播端，但**已经没有 worker 在往里推**——播放器连上去收到空流，
    /// 一直等到超时，面板上却显示「有会话、有连接」。摘掉之后下一个订阅会
    /// 新建会话并起一个新 worker。
    pub fn remove(&self, room: &str, session_id: u64) -> bool {
        let mut sessions = self.sessions.write();
        match sessions.get(room) {
            Some(s) if s.id == session_id => {
                sessions.remove(room);
                true
            }
            _ => false,
        }
    }

    /// 主动停一个会话（通知 worker 退出并移除）。
    pub fn stop(&self, room: &str) -> bool {
        let mut sessions = self.sessions.write();
        match sessions.remove(room) {
            Some(s) => {
                let _ = s.stop.try_send(());
                true
            }
            None => false,
        }
    }

    /// 会话数。
    pub fn len(&self) -> usize {
        self.sessions.read().len()
    }

    /// 是否没有会话。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 转发任务的输入。
pub struct RelayJob {
    /// 房间名（URL 路径段）。
    pub room: String,
    /// 取流计划。
    pub plan: StreamPlan,
    /// HTTP 客户端（按计划出口腿选）。
    pub http: Arc<dyn HttpClient>,
    /// ffmpeg 路径。
    pub ffmpeg: String,
    /// 会话 ID。
    pub session_id: u64,
    /// 停止信号。
    pub stop_rx: mpsc::Receiver<()>,
    /// 当前配置快照。
    pub config: Arc<vigilrec_config::Config>,
    /// 取流计划提供方（断线重签 / Agora token 续期用）。
    pub plans: Arc<dyn PlanProvider>,
    /// 会话临时目录（FIFO 桥接文件等）。
    pub work_dir: PathBuf,
    /// 计划出口腿的代理 URL（RTMP/Native 用）。
    pub proxy_url: Option<String>,
}

/// 转推结果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RelayOutcome {
    /// 处理的分片数。
    pub segments: u64,
    /// 产出的 FLV 元素数。
    pub elements: u64,
    /// 广播字节数。
    pub bytes: u64,
    /// 结束原因。
    pub reason: String,
}

impl RelayOutcome {
    fn reason(mut self, why: impl Into<String>) -> Self {
        self.reason = why.into();
        self
    }
}

/// 运行一次转推直到结束（按取流计划分派到对应协议链）。
///
/// `manager` 只用来推预缓冲与更新状态；广播本身走 `tx`。
pub async fn run(manager: Arc<RelayManager>, job: RelayJob, cancel: CancelFlag) -> RelayOutcome {
    let room = job.room.clone();
    let session_id = job.session_id;
    let plan = job.plan.clone();
    let out = match plan {
        StreamPlan::Hls(_) | StreamPlan::Dash(_) => {
            run_playlist(Arc::clone(&manager), job, cancel).await
        }
        StreamPlan::Flv(_) => run_flv(Arc::clone(&manager), job, cancel).await,
        StreamPlan::Rtmp(_) => run_rtmp(Arc::clone(&manager), job, cancel).await,
        StreamPlan::Direct(_) => run_direct(Arc::clone(&manager), job, cancel).await,
        StreamPlan::WebRtc(_) => run_webrtc(Arc::clone(&manager), job, cancel).await,
        StreamPlan::Native(_) => run_native(Arc::clone(&manager), job, cancel).await,
        StreamPlan::NativeGuest(_) => run_native_guest(Arc::clone(&manager), job, cancel).await,
    };
    // worker 退出即摘会话：留着会让下一个订阅连上一个没有生产者的广播端。
    manager.remove(&room, session_id);
    out
}

/// 原有 HLS/DASH 分片链：拉清单 → 下载分片 → ffmpeg 转 FLV。
async fn run_playlist(
    manager: Arc<RelayManager>,
    job: RelayJob,
    cancel: CancelFlag,
) -> RelayOutcome {
    let mut out = RelayOutcome::default();
    let RelayJob {
        room,
        plan,
        http,
        ffmpeg,
        session_id,
        mut stop_rx,
        plans: _,
        config: _,
        work_dir: _,
        proxy_url: _,
    } = job;

    let (url, headers, variant, key_decoder) = match &plan {
        StreamPlan::Hls(h) => (h.url.clone(), h.headers.clone(), h.variant, h.keys.decoder),
        StreamPlan::Dash(d) => (d.url.clone(), d.headers.clone(), d.variant, None),
        _ => {
            manager.set_state(
                &room,
                session_id,
                RelayState::Error("只有 HLS / DASH 能转推".to_string()),
            );
            return out.reason("unsupported_plan");
        }
    };

    manager.set_state(&room, session_id, RelayState::Connecting);
    let source = Arc::new(HttpPlaylistSource::new(
        Arc::clone(&http),
        url,
        headers.clone(),
        media_variant(variant),
    ));
    let fetcher = Arc::new(HttpSegmentFetcher::new(
        Arc::clone(&http),
        headers,
        key_decoder,
    ));
    let limiter = DownloadRateLimiter::new(0);

    // converter 推迟到**首个分片到手**再起：`-f` 必须匹配真实字节（HLS 可能
    // 是 fMP4 也可能是经典 TS，同一平台不同线路都会变），而起之前无从得知。
    // 硬写 `-f mp4` 遇到 TS 源会立刻报 `moov atom not found`，转推永远起不来。
    let mut converter: Option<Converter> = None;
    let mut chunker_task: Option<tokio::task::JoinHandle<(u64, u64)>> = None;

    let mut downloaded: HashSet<u64> = HashSet::new();
    let mut last_feed = vigilrec_config::clock::mono();
    let mut stall_refreshes = 0u32;

    loop {
        if stop_rx.try_recv().is_ok() {
            out = out.reason("stopped");
            break;
        }
        if cancel.is_cancelled() {
            out = out.reason("cancelled");
            break;
        }
        if manager.is_idle(&room, session_id, IDLE_STOP_SECS) {
            out = out.reason("idle");
            break;
        }
        if last_feed.elapsed() >= Duration::from_secs(FEED_STALL_SECS) {
            if stall_refreshes >= STALL_REFRESH_TRIES {
                out = out.reason("feed_stalled");
                break;
            }
            stall_refreshes += 1;
            tracing::warn!(room = %room, "转推喂流停滞，重建上游");
            last_feed = vigilrec_config::clock::mono();
        }

        let fetched = match source.fetch().await {
            Ok(f) => f,
            Err(e) => {
                manager.set_state(&room, session_id, RelayState::Offline);
                out = out.reason(format!("playlist: {e}"));
                break;
            }
        };
        let mut fresh = 0usize;
        let mut write_failed = false;
        for seg in &fetched.playlist.segments {
            if !downloaded.insert(seg.seq) {
                continue;
            }
            fresh += 1;
            let mut job = DownloadJob::new(seg.seq, seg.url.clone(), seg.duration_ms);
            // 两个 crate 的 `ByteRange` 字段顺序不同（media 是「长度 + 可选偏移」，
            // capture 是「偏移 + 长度」），必须显式转换——直接赋值编译不过，而这
            // 正是防止把两者混用的地方。
            job.byte_range = seg
                .byte_range
                .map(|r| vigilrec_capture::ByteRange::new(r.offset.unwrap_or(0), r.length));
            job.key_spec = seg.key.clone();
            match fetcher.fetch(&job, &limiter, &cancel).await {
                SegmentOutcome::Downloaded { bytes, data, .. } => {
                    out.segments += 1;
                    out.bytes += bytes;
                    if data.is_empty() {
                        continue;
                    }
                    if converter.is_none() {
                        let fmt = input_format(&data);
                        match spawn_converter(&ffmpeg, fmt) {
                            Ok(mut c) => {
                                chunker_task = Some(spawn_chunker_task(
                                    Arc::clone(&manager),
                                    room.clone(),
                                    session_id,
                                    c.stdout.take(),
                                ));
                                converter = Some(c);
                                tracing::info!(room = %room, format = fmt, "转推 converter 已启动");
                            }
                            Err(e) => {
                                manager.set_state(&room, session_id, RelayState::Error(e.clone()));
                                out = out.reason(e);
                                write_failed = true;
                                break;
                            }
                        }
                    }
                    if let Some(c) = converter.as_mut() {
                        if c.write(&data).await.is_err() {
                            out = out.reason("converter_closed");
                            write_failed = true;
                            break;
                        }
                    }
                }
                SegmentOutcome::Skipped { reason, .. } => {
                    tracing::warn!(room = %room, seq = seg.seq, %reason, "转推分片跳过");
                }
                SegmentOutcome::Cancelled => {
                    out = out.reason("cancelled");
                    write_failed = true;
                    break;
                }
            }
        }
        if write_failed {
            break;
        }
        if fresh > 0 {
            last_feed = vigilrec_config::clock::mono();
            stall_refreshes = 0;
            if converter.is_some() {
                manager.set_state(&room, session_id, RelayState::Live);
            }
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(PLAYLIST_POLL_MS)) => {}
            _ = stop_rx.recv() => { out = out.reason("stopped"); break; }
        }
    }

    // 关 stdin 让 ffmpeg 收尾，stdout 任务自然结束。
    //
    // 必须先关 stdin 再等：stdout 任务在 `read` 上阻塞，ffmpeg 不退出它就不返回。
    if let Some(mut c) = converter {
        drop(c.stdin.take());
        let _ = c.child.wait().await;
    }
    if let Some(task) = chunker_task {
        let (elements, bytes) = task.await.unwrap_or((0, 0));
        out.elements = elements;
        // 广播字节数取两者较大：`out.bytes` 是下载字节（含 init 段与密钥），
        // FLV 字节是转换后的实际产出，报给用户看的是后者更直观。
        if bytes > out.bytes {
            out.bytes = bytes;
        }
    }
    out
}

/// 房间名安全化（临时目录/FIFO 文件名用）。
fn safe_room(room: &str) -> String {
    room.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn session_dir(work_dir: &Path, room: &str, session_id: u64) -> PathBuf {
    work_dir.join(format!("{}-{}", safe_room(room), session_id))
}

fn cleanup_session_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// 监听 stop_rx 与空闲超时，统一转成 CancelFlag 传给各协议驱动。
fn spawn_stop_watch(
    manager: Arc<RelayManager>,
    room: String,
    session_id: u64,
    mut stop_rx: mpsc::Receiver<()>,
) -> (CancelFlag, tokio::task::JoinHandle<()>) {
    let cancel = CancelFlag::new();
    let c = cancel.clone();
    let handle = vigilrec_task::TaskSet::process_global().spawn("relay-stop-watch", async move {
        loop {
            tokio::select! {
                _ = stop_rx.recv() => {
                    c.cancel();
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if manager.is_idle(&room, session_id, IDLE_STOP_SECS) {
                        c.cancel();
                        break;
                    }
                }
            }
        }
    });
    (cancel, handle)
}

/// 创建 Unix FIFO（用于把现有落盘驱动器的字节流旁路给转推 worker）。
fn create_fifo(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let _ = std::fs::remove_file(path);
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .map_err(|e| format!("mkfifo 不可用：{e}"))?;
    if !status.success() {
        return Err(format!("mkfifo 失败：{}", path.display()));
    }
    Ok(())
}

/// 一个 FIFO 读取桥：后台线程读 FIFO 发到 channel，并持有一个 dummy writer
/// 防止 driver 尚未打开写端时 reader 永久阻塞在 `open` 上。
struct FifoPipe {
    path: PathBuf,
    rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
    close_tx: Option<std::sync::mpsc::Sender<()>>,
    dummy: Option<std::thread::JoinHandle<()>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl FifoPipe {
    fn create(path: PathBuf) -> Result<Self, String> {
        create_fifo(&path)?;
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let read_path = path.clone();
        let reader = std::thread::spawn(move || {
            let Ok(mut file) = std::fs::File::open(&read_path) else {
                return;
            };
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match std::io::Read::read(&mut file, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
        let dummy_path = path.clone();
        let dummy = std::thread::spawn(move || {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&dummy_path) {
                let _ = close_rx.recv();
                drop(file);
            }
        });
        Ok(Self {
            path,
            rx: Some(rx),
            close_tx: Some(close_tx),
            dummy: Some(dummy),
            reader: Some(reader),
        })
    }

    fn take_rx(&mut self) -> mpsc::UnboundedReceiver<Vec<u8>> {
        self.rx.take().expect("FifoPipe rx")
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FifoPipe {
    fn drop(&mut self) {
        self.rx.take();
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.dummy.take() {
            let _ = h.join();
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// MPEG-TS 字节 → 常驻 ffmpeg 转 FLV（`-c copy`）→ FLV chunker 广播。
#[derive(Default)]
struct TsFlvSink {
    converter: Option<Converter>,
    chunker: Option<tokio::task::JoinHandle<(u64, u64)>>,
}

impl TsFlvSink {
    async fn write(
        &mut self,
        manager: &Arc<RelayManager>,
        room: &str,
        session_id: u64,
        ffmpeg: &str,
        data: &[u8],
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        if self.converter.is_none() {
            let mut c = spawn_converter(ffmpeg, "mpegts")?;
            self.chunker = Some(spawn_chunker_task(
                Arc::clone(manager),
                room.to_string(),
                session_id,
                c.stdout.take(),
            ));
            self.converter = Some(c);
        }
        let Some(c) = self.converter.as_mut() else {
            return Ok(());
        };
        c.write(data)
            .await
            .map_err(|e| format!("converter_closed: {e}"))
    }

    async fn finish(&mut self) -> (u64, u64) {
        if let Some(mut c) = self.converter.take() {
            drop(c.stdin.take());
            let _ = c.child.wait().await;
        }
        match self.chunker.take() {
            Some(task) => task.await.unwrap_or((0, 0)),
            None => (0, 0),
        }
    }
}

/// 跑一个「TS 字节源驱动 + TS→FLV 转发」的会话。
async fn pump_ts_driver<F>(
    manager: Arc<RelayManager>,
    room: String,
    session_id: u64,
    ffmpeg: String,
    driver: F,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    cancel: CancelFlag,
) -> RelayOutcome
where
    F: Future<Output = Result<(), String>>,
{
    let mut feed = TsFlvSink::default();
    let mut driver = Box::pin(driver);
    let mut driver_done = false;
    let reason: String;
    loop {
        tokio::select! {
            res = &mut driver => {
                driver_done = true;
                match res {
                    Ok(()) => reason = "driver_ended".to_string(),
                    Err(e) => {
                        manager.set_state(&room, session_id, RelayState::Offline);
                        reason = e;
                    }
                }
                break;
            }
            chunk = rx.recv() => {
                match chunk {
                    Some(data) => {
                        if let Err(e) = feed.write(&manager, &room, session_id, &ffmpeg, &data).await {
                            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
                            reason = e;
                            cancel.cancel();
                            break;
                        }
                    }
                    None => {
                        reason = "source_eof".to_string();
                        cancel.cancel();
                        break;
                    }
                }
            }
        }
    }
    if !driver_done {
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut driver).await;
    }
    let (elements, bytes) = feed.finish().await;
    RelayOutcome {
        segments: 0,
        elements,
        bytes,
        reason: if reason.is_empty() {
            "stopped".to_string()
        } else {
            reason
        },
    }
}

/// FLV 直链：复用 FLV 录制驱动（断线重连/去重/时间戳续接）经 FIFO 广播。
async fn run_flv(manager: Arc<RelayManager>, job: RelayJob, _cancel: CancelFlag) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http,
        ffmpeg: _,
        session_id,
        stop_rx,
        config,
        plans: _,
        work_dir,
        proxy_url: _,
    } = job;
    let StreamPlan::Flv(flv) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let dir = session_dir(&work_dir, &room, session_id);
    let mut pipe = match FifoPipe::create(dir.join("live.flv")) {
        Ok(p) => p,
        Err(e) => {
            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            return RelayOutcome::default().reason(e);
        }
    };
    let mut rx = pipe.take_rx();
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);
    let media = pipe.path().to_path_buf();
    let cancel_driver = gate_cancel.clone();
    let driver = async move {
        let job = vigilrec_capture::flv_driver::FlvJob {
            client: http,
            url: flv.url.clone(),
            headers: flv.headers.clone(),
            ffmpeg_path: config.recorder.ffmpeg_path.clone(),
            ts_output: false,
            resolver: None,
            media,
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: config.recorder.max_retries,
            rw_timeout_sec: config.recorder.flv.rw_timeout_sec,
            buf_size_kb: config.recorder.flv.buf_size_kb,
            reconnect_delay_max: config.recorder.flv.reconnect_delay_max,
            started_ms: vigilrec_config::clock::wall_ms(),
            on_part: None,
            progress: None,
            cancel: cancel_driver,
        };
        vigilrec_capture::flv_driver::record_flv(job)
            .await
            .map(|_| ())
            .map_err(|e| format!("flv:{}:{}", e.code, e.message))
    };
    let mut driver = Box::pin(driver);
    let mut driver_done = false;
    let mut chunker = FlvChunker::new();
    let mut elements = 0u64;
    let mut bytes = 0u64;
    let mut live_set = false;
    let reason: String;
    loop {
        tokio::select! {
            res = &mut driver => {
                driver_done = true;
                match res {
                    Ok(()) => reason = "driver_ended".to_string(),
                    Err(e) => {
                        manager.set_state(&room, session_id, RelayState::Offline);
                        reason = e;
                    }
                }
                break;
            }
            chunk = rx.recv() => {
                match chunk {
                    Some(data) => {
                        let parsed = chunker.push(&data);
                        if !parsed.is_empty() && !live_set {
                            live_set = true;
                            manager.set_state(&room, session_id, RelayState::Live);
                        }
                        for (elem, key) in parsed {
                            elements += 1;
                            bytes += elem.len() as u64;
                            manager.push(&room, session_id, Arc::new(elem), key);
                        }
                    }
                    None => {
                        reason = "source_eof".to_string();
                        break;
                    }
                }
            }
        }
    }
    if !driver_done {
        gate_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut driver).await;
    }
    watch.abort();
    drop(pipe);
    cleanup_session_dir(&dir);
    RelayOutcome {
        segments: 0,
        elements,
        bytes,
        reason: if reason.is_empty() {
            "stopped".to_string()
        } else {
            reason
        },
    }
}

/// RTMP：复用 RTMP 驱动（ffmpeg 协议终结 + 代理隧道 + 断流重签）经 FIFO 转 FLV。
async fn run_rtmp(manager: Arc<RelayManager>, job: RelayJob, _cancel: CancelFlag) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http: _,
        ffmpeg,
        session_id,
        stop_rx,
        config,
        plans,
        work_dir,
        proxy_url,
    } = job;
    let StreamPlan::Rtmp(rtmp) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let dir = session_dir(&work_dir, &room, session_id);
    let mut pipe = match FifoPipe::create(dir.join("live.ts")) {
        Ok(p) => p,
        Err(e) => {
            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            return RelayOutcome::default().reason(e);
        }
    };
    let rx = pipe.take_rx();
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);
    let media = pipe.path().to_path_buf();
    let room_refresh = room.clone();
    let refresh: vigilrec_capture::rtmp_driver::RtmpRefresh = Arc::new(move || {
        let plans = Arc::clone(&plans);
        let room = room_refresh.clone();
        let fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, String>> + Send>,
        > = Box::pin(async move {
            match plans.plan_for(&room).await {
                Ok(StreamPlan::Rtmp(p)) => Ok(p.url),
                Ok(_) => Err("房间当前不是 RTMP 流".to_string()),
                Err(e) => Err(e),
            }
        });
        fut
    });
    let cancel_driver = gate_cancel.clone();
    let driver_ffmpeg = ffmpeg.clone();
    let driver = async move {
        let job = vigilrec_capture::rtmp_driver::RtmpJob {
            ffmpeg_path: driver_ffmpeg,
            url: rtmp.url.clone(),
            proxy: proxy_url.unwrap_or_default(),
            media,
            rw_timeout_sec: config.recorder.flv.rw_timeout_sec,
            max_duration_sec: 0,
            max_size_mb: 0,
            started_ms: vigilrec_config::clock::wall_ms(),
            on_part: None,
            refresh: Some(refresh),
            cancel: cancel_driver,
        };
        vigilrec_capture::rtmp_driver::record_rtmp(job)
            .await
            .map(|_| ())
            .map_err(|e| format!("rtmp:{}:{}", e.code, e.message))
    };
    let out = pump_ts_driver(manager, room, session_id, ffmpeg, driver, rx, gate_cancel).await;
    watch.abort();
    drop(pipe);
    cleanup_session_dir(&dir);
    out
}

/// Direct 直链：HttpClient 流式读取（保持指纹/代理/请求头）→ FIFO → FLV。
struct RelayChunkSink {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

#[async_trait::async_trait]
impl vigilrec_net::ChunkSink for RelayChunkSink {
    async fn chunk(&mut self, data: &[u8]) -> Result<(), vigilrec_net::NetError> {
        if data.is_empty() {
            return Ok(());
        }
        self.tx
            .send(data.to_vec())
            .map_err(|_| vigilrec_net::NetError::Request("relay channel closed".to_string()))
    }
}

async fn run_direct(
    manager: Arc<RelayManager>,
    job: RelayJob,
    _cancel: CancelFlag,
) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http,
        ffmpeg,
        session_id,
        stop_rx,
        config: _,
        plans: _,
        work_dir: _,
        proxy_url: _,
    } = job;
    let StreamPlan::Direct(direct) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cancel_driver = gate_cancel.clone();
    let url = direct.url.clone();
    let headers = direct.headers.clone();
    let container = direct.container;
    let driver = async move {
        let mut round = 0u32;
        loop {
            if cancel_driver.is_cancelled() {
                return Ok(());
            }
            let mut sink = RelayChunkSink { tx: tx.clone() };
            match http.get_stream(&url, &headers, &mut sink).await {
                Ok(head) if head.status == 200 => {
                    round = 0;
                }
                Ok(head) => {
                    return Err(format!("direct HTTP {}", head.status));
                }
                Err(e) => {
                    if cancel_driver.is_cancelled() {
                        return Ok(());
                    }
                    round = round.saturating_add(1);
                    if round >= 3 {
                        return Err(format!("direct: {e}"));
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = cancel_driver.cancelled() => return Ok(()),
            }
        }
    };
    // DirectPlan 只有 Ts/Mp4/Unknown；容器映射与录制路径一致。
    let fmt = match container {
        vigilrec_sources::Container::Ts => "mpegts",
        _ => "mp4",
    };
    let mut feed = FeedWithFormat {
        format: fmt,
        inner: TsFlvSink::default(),
    };
    let mut driver = Box::pin(driver);
    let mut driver_done = false;
    let reason: String;
    let mut rx = rx;
    loop {
        tokio::select! {
            res = &mut driver => {
                driver_done = true;
                match res {
                    Ok(()) => reason = "driver_ended".to_string(),
                    Err(e) => {
                        manager.set_state(&room, session_id, RelayState::Offline);
                        reason = e;
                    }
                }
                break;
            }
            chunk = rx.recv() => {
                match chunk {
                    Some(data) => {
                        if let Err(e) = feed.write(&manager, &room, session_id, &ffmpeg, &data).await {
                            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
                            reason = e;
                            gate_cancel.cancel();
                            break;
                        }
                    }
                    None => {
                        reason = "source_eof".to_string();
                        break;
                    }
                }
            }
        }
    }
    if !driver_done {
        gate_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver).await;
    }
    watch.abort();
    let (elements, bytes) = feed.inner.finish().await;
    RelayOutcome {
        segments: 0,
        elements,
        bytes,
        reason: if reason.is_empty() {
            "stopped".to_string()
        } else {
            reason
        },
    }
}

/// 带指定输入封装名的 TS/MP4→FLV 缓冲。
struct FeedWithFormat {
    format: &'static str,
    inner: TsFlvSink,
}

impl FeedWithFormat {
    async fn write(
        &mut self,
        manager: &Arc<RelayManager>,
        room: &str,
        session_id: u64,
        ffmpeg: &str,
        data: &[u8],
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        if self.inner.converter.is_none() {
            let mut c = spawn_converter(ffmpeg, self.format)?;
            self.inner.chunker = Some(spawn_chunker_task(
                Arc::clone(manager),
                room.to_string(),
                session_id,
                c.stdout.take(),
            ));
            self.inner.converter = Some(c);
        }
        let Some(c) = self.inner.converter.as_mut() else {
            return Ok(());
        };
        c.write(data)
            .await
            .map_err(|e| format!("converter_closed: {e}"))
    }
}

/// BIGO 原生 TCP（`Native`）：NatveTsMux 输出 MPEG-TS → FIFO → FLV。
async fn run_native(
    manager: Arc<RelayManager>,
    job: RelayJob,
    _cancel: CancelFlag,
) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http: _,
        ffmpeg,
        session_id,
        stop_rx,
        config,
        plans,
        work_dir,
        proxy_url,
    } = job;
    let StreamPlan::Native(native) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let dir = session_dir(&work_dir, &room, session_id);
    let mut pipe = match FifoPipe::create(dir.join("live.ts")) {
        Ok(p) => p,
        Err(e) => {
            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            return RelayOutcome::default().reason(e);
        }
    };
    let rx = pipe.take_rx();
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);
    let media = pipe.path().to_path_buf();
    let refresh_sid = native.channel.sid;
    let refresh_uid = native.owner_uid;
    let room_refresh = room.clone();
    let refresh: Option<vigilrec_bigo::native_driver::NativeRefresh> = {
        let plans = plans;
        Some(Arc::new(move || {
            let plans = Arc::clone(&plans);
            let room = room_refresh.clone();
            let fut: std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = vigilrec_bigo::native_driver::NativeRefreshOutcome,
                        > + Send,
                >,
            > = Box::pin(async move {
                match plans.plan_for(&room).await {
                    Ok(StreamPlan::Native(plan))
                        if plan.channel.sid == refresh_sid && plan.owner_uid == refresh_uid =>
                    {
                        vigilrec_bigo::native_driver::NativeRefreshOutcome::Channel(plan.channel)
                    }
                    Ok(_) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended,
                    Err(e)
                        if e.contains("room_offline")
                            || e.contains("offline")
                            || e.contains("room_not_found") =>
                    {
                        vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended
                    }
                    Err(e) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Failed(e),
                }
            });
            fut
        }))
    };
    let cancel_driver = gate_cancel.clone();
    let driver = async move {
        let job = vigilrec_bigo::native_driver::NativeJob {
            channel: native.channel.clone(),
            owner_uid: native.owner_uid,
            media,
            max_duration_sec: 0,
            max_size_mb: 0,
            max_retries: config.recorder.max_retries,
            reconnect_delay_max: config.recorder.flv.reconnect_delay_max,
            started_ms: vigilrec_config::clock::wall_ms(),
            on_part: None,
            progress: None,
            refresh,
            media_proxy: proxy_url,
            cancel: cancel_driver,
        };
        vigilrec_bigo::native_driver::record_native(job)
            .await
            .map(|_| ())
            .map_err(|e| format!("native:{}:{}", e.code, e.message))
    };
    let out = pump_ts_driver(manager, room, session_id, ffmpeg, driver, rx, gate_cancel).await;
    watch.abort();
    drop(pipe);
    cleanup_session_dir(&dir);
    out
}

/// BIGO 原生多嘉宾分轨：只转主播（owner）那一路，其余轨写入 discard FIFO 丢弃。
async fn run_native_guest(
    manager: Arc<RelayManager>,
    job: RelayJob,
    _cancel: CancelFlag,
) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http: _,
        ffmpeg,
        session_id,
        stop_rx,
        config: _,
        plans,
        work_dir,
        proxy_url,
    } = job;
    let StreamPlan::NativeGuest(guest) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let dir = session_dir(&work_dir, &room, session_id);
    let mut host_pipe = match FifoPipe::create(dir.join("host.ts")) {
        Ok(p) => p,
        Err(e) => {
            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            return RelayOutcome::default().reason(e);
        }
    };
    let mut discard_pipe = match FifoPipe::create(dir.join("discard.ts")) {
        Ok(p) => p,
        Err(e) => {
            manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            return RelayOutcome::default().reason(e);
        }
    };
    let rx = host_pipe.take_rx();
    let mut discard_rx = discard_pipe.take_rx();
    let drain = vigilrec_task::TaskSet::process_global().spawn("relay-guest-drain", async move {
        while discard_rx.recv().await.is_some() {}
    });
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);
    let host_path = host_pipe.path().to_path_buf();
    let discard_path = discard_pipe.path().to_path_buf();
    let owner_uid = guest.owner_uid;
    let namer: vigilrec_bigo::GuestNamer = Arc::new(move |uid, _part_no, _started_ms| {
        if uid == owner_uid {
            host_path.clone()
        } else {
            discard_path.clone()
        }
    });
    let refresh_sid = guest.channel.sid;
    let refresh_uid = guest.owner_uid;
    let refresh_kind = guest.kind;
    let room_refresh = room.clone();
    let refresh: Option<vigilrec_bigo::native_driver::NativeRefresh> = {
        let plans = plans;
        Some(Arc::new(move || {
            let plans = Arc::clone(&plans);
            let room = room_refresh.clone();
            let fut: std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = vigilrec_bigo::native_driver::NativeRefreshOutcome,
                        > + Send,
                >,
            > = Box::pin(async move {
                match plans.plan_for(&room).await {
                    Ok(StreamPlan::NativeGuest(plan))
                        if plan.channel.sid == refresh_sid
                            && plan.owner_uid == refresh_uid
                            && plan.kind == refresh_kind =>
                    {
                        vigilrec_bigo::native_driver::NativeRefreshOutcome::Channel(plan.channel)
                    }
                    Ok(_) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended,
                    Err(e)
                        if e.contains("room_offline")
                            || e.contains("offline")
                            || e.contains("room_not_found") =>
                    {
                        vigilrec_bigo::native_driver::NativeRefreshOutcome::Ended
                    }
                    Err(e) => vigilrec_bigo::native_driver::NativeRefreshOutcome::Failed(e),
                }
            });
            fut
        }))
    };
    let cancel_driver = gate_cancel.clone();
    let driver = async move {
        let job = vigilrec_bigo::GuestJob {
            channel: guest.channel.clone(),
            owner_uid: guest.owner_uid,
            hybrid: matches!(guest.kind, vigilrec_sources::GuestKind::Hybrid),
            namer,
            max_duration_sec: 0,
            max_size_mb: 0,
            on_part: None,
            on_track: None,
            refresh,
            media_proxy: proxy_url,
            cancel: cancel_driver,
        };
        vigilrec_bigo::record_native_guest(job)
            .await
            .map(|_| ())
            .map_err(|e| format!("native_guest:{}:{}", e.code, e.message))
    };
    let out = pump_ts_driver(manager, room, session_id, ffmpeg, driver, rx, gate_cancel).await;
    watch.abort();
    drain.abort();
    drop(host_pipe);
    drop(discard_pipe);
    cleanup_session_dir(&dir);
    out
}

/// Agora（WebRTC）：收流通道直发 H264/Ogg → ffmpeg 封装 FLV（音频 Opus 转 AAC）。
async fn run_webrtc(
    manager: Arc<RelayManager>,
    job: RelayJob,
    _cancel: CancelFlag,
) -> RelayOutcome {
    let RelayJob {
        room,
        plan,
        http,
        ffmpeg,
        session_id,
        stop_rx,
        config,
        plans,
        work_dir,
        proxy_url: _,
    } = job;
    let StreamPlan::WebRtc(rtc) = plan else {
        return RelayOutcome::default().reason("plan_mismatch");
    };
    manager.set_state(&room, session_id, RelayState::Connecting);
    let dir = session_dir(&work_dir, &room, session_id);
    let _ = std::fs::create_dir_all(&dir);
    let (gate_cancel, watch) =
        spawn_stop_watch(Arc::clone(&manager), room.clone(), session_id, stop_rx);

    let (video_tx, mut video_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let fps_hint = Arc::new(AtomicU64::new(0));
    let room_refresh = room.clone();
    let plans_refresh = Arc::clone(&plans);
    let refresh: vigilrec_agora::session::TokenRefresh = Arc::new(move || {
        let plans = Arc::clone(&plans_refresh);
        let room = room_refresh.clone();
        let fut: std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<vigilrec_agora::session::SessionPlan, String>,
                    > + Send,
            >,
        > = Box::pin(async move {
            match plans.plan_for(&room).await {
                Ok(StreamPlan::WebRtc(p)) => Ok(vigilrec_agora::session::SessionPlan {
                    app_id: p.app_id,
                    channel: p.channel,
                    token: p.token,
                    uid: p.uid,
                    uid_str: p.uid_str,
                    string_uid: p.string_uid,
                }),
                Ok(_) => Err("重新解析返回的不是 WebRTC 计划".to_string()),
                Err(e) => Err(e),
            }
        });
        fut
    });
    let agora_plan = vigilrec_agora::session::SessionPlan {
        app_id: rtc.app_id.clone(),
        channel: rtc.channel.clone(),
        token: rtc.token.clone(),
        uid: rtc.uid,
        uid_str: rtc.uid_str.clone(),
        string_uid: rtc.string_uid,
    };
    let cancel_driver = gate_cancel.clone();
    let agora_job = vigilrec_agora::session::AgoraJob::new(agora_plan, &dir, safe_room(&room))
        .with_audio_mode(vigilrec_agora::AudioMode::Copy)
        .with_cloud_proxy(config.agora.cloud_proxy)
        .with_segment_limits(0, 0)
        .with_output(dir.join("relay.mp4"), vigilrec_config::clock::wall_ms())
        .with_http(http)
        .with_cancel(cancel_driver)
        .with_tools(
            config.recorder.ffmpeg_path.clone(),
            config.recorder.ffprobe_path.clone(),
        )
        .with_token_refresh(refresh)
        .with_live_output(video_tx, Arc::clone(&fps_hint));
    let mut driver_handle =
        vigilrec_task::TaskSet::process_global().spawn("relay-webrtc", async move {
            vigilrec_agora::session::record(agora_job)
                .await
                .map(|_| ())
                .map_err(|e| format!("agora:{}:{}", e.code, e.message))
        });

    // 先等出首批视频/音频字节（同时拿到实时帧率提示），再启动 ffmpeg。
    // Agora 建连（选路→join→DTLS→首帧）常态 3~8 秒，不能按固定 3.5s 收口；
    // 等待上限放宽到 45 秒，直到 driver 自己报错/取消。
    let mut video_buf: Vec<u8> = Vec::new();
    let mut driver_result: Option<Result<Result<(), String>, tokio::task::JoinError>> = None;
    let collect_start = tokio::time::Instant::now();
    let min_wait = collect_start + Duration::from_millis(1200);
    let hard_deadline = collect_start + Duration::from_secs(45);
    loop {
        let now = tokio::time::Instant::now();
        if now >= min_wait && fps_hint.load(Ordering::Relaxed) > 0 && !video_buf.is_empty() {
            break;
        }
        if now >= hard_deadline {
            break;
        }
        let next_tick = if now < min_wait {
            min_wait
        } else {
            hard_deadline
        };
        tokio::select! {
            res = &mut driver_handle => {
                driver_result = Some(res);
                break;
            }
            chunk = video_rx.recv() => {
                if let Some(d) = chunk {
                    video_buf.extend_from_slice(&d);
                }
            }
            _ = tokio::time::sleep_until(next_tick) => {}
        }
    }
    if let Some(res) = &driver_result {
        // 驱动在出流前就结束了。
        let reason = match res {
            Ok(Ok(())) => "driver_ended".to_string(),
            Ok(Err(e)) => e.clone(),
            Err(_) => "driver_panicked".to_string(),
        };
        manager.set_state(&room, session_id, RelayState::Offline);
        watch.abort();
        cleanup_session_dir(&dir);
        return RelayOutcome::default().reason(reason);
    }
    if video_buf.is_empty() {
        gate_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut driver_handle).await;
        watch.abort();
        cleanup_session_dir(&dir);
        manager.set_state(&room, session_id, RelayState::Offline);
        return RelayOutcome::default().reason("no_video_frame");
    }
    let _ = plans;

    let fps_milli = fps_hint.load(Ordering::Relaxed);
    let fps = if fps_milli > 0 {
        (fps_milli as f64 / 1000.0).clamp(5.0, 60.0)
    } else {
        25.0
    };
    // 仅视频封装：Agora 的 Ogg 音频与实时视频混流会在 ffmpeg 侧因等待
    // 交错/时间轴而缓冲不输出，先保证房间可播（纯视频 FLV）。
    let mut cmd = tokio::process::Command::new(&ffmpeg);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        // 探测窗口要给到 32KB：`-probesize 32` 会让 raw h264 解析器给后续
        // 所有帧同一个 DTS（FLV 时间戳卡死、播放器无法播）；32KB 既能正确
        // 出时间戳，又只多等一帧级缓冲。
        "-probesize",
        "32768",
        "-analyzeduration",
        "0",
        "-f",
        "h264",
        "-r",
        &format!("{fps:.3}"),
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-c:v",
        "copy",
        "-an",
        "-f",
        "flv",
        "pipe:1",
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(mut c) => {
            if let Some(err) = c.stderr.take() {
                vigilrec_task::TaskSet::process_global().spawn(
                    "relay-webrtc-ffmpeg-stderr",
                    async move {
                        use tokio::io::AsyncBufReadExt;
                        let mut reader = tokio::io::BufReader::new(err);
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let s = line.trim();
                                    if !s.is_empty() {
                                        tracing::warn!(stderr = %s, "WebRTC 转推 ffmpeg");
                                    }
                                }
                            }
                        }
                    },
                );
            }
            c
        }
        Err(e) => {
            gate_cancel.cancel();
            let _ = driver_handle.await;
            watch.abort();
            cleanup_session_dir(&dir);
            manager.set_state(
                &room,
                session_id,
                RelayState::Error(format!("ffmpeg spawn: {e}")),
            );
            return RelayOutcome::default().reason(format!("ffmpeg_spawn: {e}"));
        }
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let chunker_task = spawn_chunker_task(Arc::clone(&manager), room.clone(), session_id, stdout);
    let mut video_task =
        vigilrec_task::TaskSet::process_global().spawn("relay-webrtc-video", async move {
            let mut chunks = 0usize;
            let mut bytes = 0usize;
            let Some(mut stdin) = stdin else {
                return;
            };
            if !video_buf.is_empty() {
                bytes += video_buf.len();
                if stdin.write_all(&video_buf).await.is_err() {
                    tracing::warn!(bytes, "relay-webrtc-video 首块写入失败");
                    return;
                }
            }
            while let Some(chunk) = video_rx.recv().await {
                chunks += 1;
                bytes += chunk.len();
                if stdin.write_all(&chunk).await.is_err() {
                    tracing::warn!(chunks, bytes, "relay-webrtc-video 写入中止");
                    break;
                }
            }
            tracing::info!(chunks, bytes, "relay-webrtc-video 输入流结束");
            let _ = stdin.shutdown().await;
        });

    let final_res = match driver_result {
        Some(r) => r,
        None => driver_handle.await,
    };
    let mut reason = match final_res {
        Ok(Ok(())) => "driver_ended".to_string(),
        Ok(Err(e)) => {
            if e.contains("stream_ended")
                || e.contains("no_publisher")
                || e.contains("agora.empty")
                || e.contains("no_media")
            {
                manager.set_state(&room, session_id, RelayState::Offline);
            } else {
                manager.set_state(&room, session_id, RelayState::Error(e.clone()));
            }
            e
        }
        Err(_) => "driver_panicked".to_string(),
    };
    if tokio::time::timeout(Duration::from_secs(3), &mut video_task)
        .await
        .is_err()
    {
        video_task.abort();
    }
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    let (elements, bytes) = chunker_task.await.unwrap_or((0, 0));
    watch.abort();
    cleanup_session_dir(&dir);
    if reason.is_empty() {
        reason = "stopped".to_string();
    }
    RelayOutcome {
        segments: 0,
        elements,
        bytes,
        reason,
    }
}

/// 从首块字节判断 ffmpeg 的输入封装名。
fn input_format(head: &[u8]) -> &'static str {
    match vigilrec_media::sniff_head(head) {
        vigilrec_media::ContainerKind::Ts => "mpegts",
        vigilrec_media::ContainerKind::Flv => "flv",
        // Unknown 也按 mp4 试：`-c copy` 对未知输入只会报错退出，而按 mp4
        // 猜错的概率远低于按 ts 猜错（HLS 主流是 fMP4，FLV 会先被嗅探命中）。
        vigilrec_media::ContainerKind::Mp4 | vigilrec_media::ContainerKind::Unknown => "mp4",
    }
}

/// 起 converter stdout 的读取与广播任务。
fn spawn_chunker_task(
    manager: Arc<RelayManager>,
    room: String,
    session_id: u64,
    stdout: Option<tokio::process::ChildStdout>,
) -> tokio::task::JoinHandle<(u64, u64)> {
    vigilrec_task::TaskSet::process_global().spawn(format!("relay-chunker:{room}"), async move {
        let mut stdout = match stdout {
            Some(s) => s,
            None => return (0, 0),
        };
        let mut chunker = FlvChunker::new();
        let mut elements = 0u64;
        let mut bytes = 0u64;
        let mut live_set = false;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let parsed = chunker.push(&buf[..n]);
                    if !parsed.is_empty() && !live_set {
                        live_set = true;
                        manager.set_state(&room, session_id, RelayState::Live);
                    }
                    for (elem, key) in parsed {
                        elements += 1;
                        bytes += elem.len() as u64;
                        let chunk: Chunk = Arc::new(elem);
                        manager.push(&room, session_id, chunk, key);
                    }
                }
            }
        }
        (elements, bytes)
    })
}

/// `sources::VariantPolicy` → `media::m3u8::VariantPolicy`。
///
/// 两个枚举长得一样但是两个类型：`sources` 是「取流计划」的词汇，
/// `media` 是「清单解析」的词汇，后者不认识房间/代理这些概念。
fn media_variant(p: VariantPolicy) -> vigilrec_media::m3u8::VariantPolicy {
    match p {
        VariantPolicy::HighestBitrate => vigilrec_media::m3u8::VariantPolicy::HighestBitrate,
        VariantPolicy::First => vigilrec_media::m3u8::VariantPolicy::First,
        VariantPolicy::MaxHeight(h) => vigilrec_media::m3u8::VariantPolicy::MaxHeight(h),
    }
}

/// ffmpeg 子进程及其管道。
struct Converter {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
}

impl Converter {
    async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self.stdin.as_mut() {
            Some(s) => s.write_all(data).await,
            None => Err(std::io::Error::other("stdin 已关闭")),
        }
    }
}

/// 起 converter：`-c copy -f flv pipe:1`。
fn spawn_converter(ffmpeg: &str, input_format: &str) -> Result<Converter, String> {
    use std::process::Stdio;

    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args(["-y"]);
    // 探测参数**按封装分别给**，不能一律压到最小：
    //
    // - fMP4：流信息全在文件头的 `moov` 里，`-probesize 32` 就够，首帧延迟最低。
    // - MPEG-TS：**没有文件头**，流清单在 PAT/PMT 里，且 PAT/PMT 每隔几百毫秒
    //   才重复一次。`-probesize 32` 连 PMT 都读不到，ffmpeg 只认出一条流
    //   （实测：音轨整条丢失，转推出来只有画面），`-analyzeduration 0` 更是
    //   直接放弃探测。给 500ms 足够覆盖两个 PMT 周期，又不会明显增加延迟。
    if input_format == "mp4" {
        cmd.args(["-probesize", "32", "-analyzeduration", "0"]);
    } else {
        cmd.args(["-probesize", "500000", "-analyzeduration", "500000"]);
    }
    cmd.args([
        "-f",
        input_format,
        "-i",
        "pipe:0",
        "-c",
        "copy",
        "-f",
        "flv",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    // `NoWindowExt` 只对 `std::process::Command` 实现；tokio 的 Command 在
    // Windows 上要直接设 creation_flags，其它平台无操作。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("起 ffmpeg 失败：{e}"))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg 没有 stdout".to_string())?;
    Ok(Converter {
        child,
        stdin,
        stdout: Some(stdout),
    })
}

/// 取流计划的提供方。
///
/// 转推 worker 需要「这个房间现在该怎么拉」，而这套判断（房间配置 → 适配器
/// → 探测 → 解析）全在 `Engine` 里。抽成 trait 而不是让 relay 直接依赖
/// `Engine`：`Engine` 还持有仓库、通知、指标等一堆东西，relay 只需要一个
/// 异步函数，依赖收窄之后单测可以直接给假实现。
#[async_trait::async_trait]
pub trait PlanProvider: Send + Sync {
    /// 取房间当前的取流计划。
    async fn plan_for(&self, room: &str) -> Result<StreamPlan, String>;

    /// 当前 `relay` 配置（热生效；默认关闭，方便单测假实现）。
    fn relay_config(&self) -> vigilrec_config::RelayConfig {
        vigilrec_config::RelayConfig::default()
    }

    /// 当前整份配置快照（转推读取编解码/重连/工具路径等参数）。
    fn config(&self) -> Arc<vigilrec_config::Config> {
        Arc::new(vigilrec_config::Config::default())
    }

    /// 按计划声明的出口腿取 HTTP 客户端。
    fn client_for(&self, _room: &str, _plan: &StreamPlan) -> Arc<dyn HttpClient> {
        vigilrec_net::PlainClient::new()
    }

    /// 按计划声明的出口腿取代理 URL（RTMP/Native 裸协议用）。
    fn proxy_for(&self, _room: &str, _plan: &StreamPlan) -> Option<String> {
        None
    }
}

/// 转推服务（HTTP 端点 + worker 生命周期）。
pub struct RelayService {
    manager: Arc<RelayManager>,
    plans: Arc<dyn PlanProvider>,
    guard: Arc<StartGuard>,
    ffmpeg: Mutex<String>,
    /// 实际监听端口（懒启动后回填）。
    port: AtomicU64,
    /// 会话临时目录根（FIFO 桥接等）。
    work_dir: RwLock<PathBuf>,
}

impl RelayService {
    /// 新建。
    pub fn new(plans: Arc<dyn PlanProvider>, _http: Arc<dyn HttpClient>) -> Arc<Self> {
        Arc::new(Self {
            manager: Arc::new(RelayManager::new()),
            plans,
            guard: Arc::new(StartGuard::new()),
            ffmpeg: Mutex::new("ffmpeg".to_string()),
            port: AtomicU64::new(0),
            work_dir: RwLock::new(std::env::temp_dir().join("vigilrec-relay")),
        })
    }

    /// 设置会话临时目录根（装配层传 `data/state/relay`）。
    pub fn set_work_dir(&self, dir: PathBuf) {
        *self.work_dir.write() = dir;
    }

    /// 当前会话临时目录根。
    pub fn work_dir(&self) -> PathBuf {
        self.work_dir.read().clone()
    }

    /// 会话管理器。
    pub fn manager(&self) -> &Arc<RelayManager> {
        &self.manager
    }

    /// 实际监听端口（0 = 还没启动）。
    pub fn port(&self) -> u16 {
        u16::try_from(self.port.load(Ordering::Relaxed)).unwrap_or(0)
    }

    /// 记录实际监听端口（懒启动成功后回填）。
    pub fn set_port(&self, port: u16) {
        self.port.store(u64::from(port), Ordering::Relaxed);
    }

    /// 当前 ffmpeg 路径。
    pub fn ffmpeg_path(&self) -> String {
        self.ffmpeg.lock().clone()
    }

    /// 设置 ffmpeg 路径（配置热更时更新）。
    pub fn set_ffmpeg(&self, path: String) {
        *self.ffmpeg.lock() = path;
    }

    /// 停一个房间的转推。
    pub fn stop(&self, room: &str) -> bool {
        self.manager.stop(room)
    }

    /// 当前是否启用转推（热读取配置）。
    pub fn enabled(&self) -> bool {
        self.plans.relay_config().enabled
    }

    /// 当前转推访问令牌（空 = 不校验）。
    pub fn token(&self) -> String {
        self.plans.relay_config().token.trim().to_string()
    }

    /// 会话列表。
    pub fn sessions(&self) -> Vec<RelaySessionView> {
        self.manager
            .sessions()
            .into_iter()
            .map(|(room, id, connections, state)| RelaySessionView {
                room,
                session_id: id,
                connections,
                state: state.as_str().to_string(),
            })
            .collect()
    }

    /// 单房间当前连接数（无会话返回 0）。
    pub fn connection_count(&self, room: &str) -> usize {
        self.manager
            .sessions()
            .into_iter()
            .find(|(r, _, _, _)| r == room)
            .map(|(_, _, c, _)| c)
            .unwrap_or(0)
    }

    /// 起一个 worker（每个房间只会有一个）。
    ///
    /// 先占位再拉计划：两个订阅几乎同时到达时，只有先拿到占位的那个会去
    /// 探测+解析，另一个直接返回——否则同一房间会起两个 converter，两路
    /// FLV 字节流灌进同一个广播通道，播放器画面会来回跳。
    fn spawn_worker(self: &Arc<Self>, room: String, new_worker: NewWorker, session_id: u64) {
        if !self.guard.try_acquire(&room) {
            return;
        }
        let this = Arc::clone(self);
        vigilrec_task::TaskSet::process_global().spawn(
            format!("relay-worker:{room}"),
            async move {
                let plan = match this.plans.plan_for(&room).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!(room = %room, error = %e, "转推取流计划失败");
                        this.manager
                            .set_state(&room, session_id, RelayState::Error(e));
                        this.manager.remove(&room, session_id);
                        this.guard.release(&room);
                        return;
                    }
                };
                let http = this.plans.client_for(&room, &plan);
                let proxy_url = this.plans.proxy_for(&room, &plan);
                let job = RelayJob {
                    room: room.clone(),
                    plan,
                    http,
                    ffmpeg: this.ffmpeg_path(),
                    session_id,
                    stop_rx: new_worker.stop_rx,
                    config: this.plans.config(),
                    plans: Arc::clone(&this.plans),
                    work_dir: this.work_dir(),
                    proxy_url,
                };
                let out = run(Arc::clone(&this.manager), job, CancelFlag::new()).await;
                tracing::info!(
                    room = %room,
                    segments = out.segments,
                    elements = out.elements,
                    bytes = out.bytes,
                    reason = %out.reason,
                    "转推会话结束"
                );
                this.guard.release(&room);
            },
        );
    }
}

/// 面板要看的会话摘要。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RelaySessionView {
    /// 房间名。
    pub room: String,
    /// 会话 ID。
    pub session_id: u64,
    /// 当前连接数。
    pub connections: usize,
    /// 状态名。
    pub state: String,
}

/// 用引擎实现 [`PlanProvider`]。
///
/// 放在 `app` 而不是 `relay` 里的 `RelayService::new` 内联实现：trait 本身
/// 不知道引擎存在，这样 `relay` 的单测可以给一个返回固定计划的假实现。
pub struct EnginePlans {
    engine: Arc<crate::engine::Engine>,
}

impl EnginePlans {
    /// 新建。
    pub fn new(engine: Arc<crate::engine::Engine>) -> Arc<Self> {
        Arc::new(Self { engine })
    }
}

/// 解析外站房间键 `ext:<platform>:<url>`（Rex 全平台房间直转用）。
fn parse_ext_key(room: &str) -> Option<(&str, &str)> {
    let rest = room.strip_prefix("ext:")?;
    let (platform, url) = rest.split_once(':')?;
    let platform = platform.trim();
    let url = url.trim();
    if platform.is_empty() || url.is_empty() {
        return None;
    }
    Some((platform, url))
}

#[async_trait::async_trait]
impl PlanProvider for EnginePlans {
    async fn plan_for(&self, room: &str) -> Result<StreamPlan, String> {
        if let Some((platform, url)) = parse_ext_key(room) {
            return self
                .engine
                .relay_plan_for_ext(platform, url)
                .await
                .map_err(|(code, msg)| format!("{code}: {msg}"));
        }
        let room_id = self
            .engine
            .room_id_by_name(room)
            .ok_or_else(|| format!("房间不存在：{room}"))?;
        self.engine
            .plan_for(&room_id)
            .await
            .map_err(|(code, msg)| format!("{code}: {msg}"))
    }

    fn relay_config(&self) -> vigilrec_config::RelayConfig {
        self.engine.store.load_full().relay.clone()
    }

    fn config(&self) -> Arc<vigilrec_config::Config> {
        self.engine.store.load_full()
    }

    fn client_for(&self, room: &str, plan: &StreamPlan) -> Arc<dyn HttpClient> {
        if let Some((platform, url)) = parse_ext_key(room) {
            return self.engine.relay_http_for_ext(platform, url, plan);
        }
        match self.engine.room_id_by_name(room) {
            Some(id) => self.engine.relay_http_for(&id, plan),
            None => self.engine.relay_http_for(room, plan),
        }
    }

    fn proxy_for(&self, room: &str, plan: &StreamPlan) -> Option<String> {
        if let Some((platform, url)) = parse_ext_key(room) {
            return self.engine.relay_proxy_for_ext(platform, url, plan);
        }
        match self.engine.room_id_by_name(room) {
            Some(id) => self.engine.relay_proxy_for(&id, plan),
            None => self.engine.relay_proxy_for(room, plan),
        }
    }
}

/// HTTP-FLV 端点路由器（`16-L7接入层` §12.2）。
///
/// 三端点：
/// - `GET /stream/{room}`：裸 FLV 流（无鉴权，见 `RelayConfig.bind` 的校验）
/// - `GET /api/relay/sessions`：会话列表
/// - `POST /api/relay/{room}/stop`：主动停
///
/// **`/stream/{room}` 必须在鉴权层外**：播放器 `<video src>` 与 ffplay 都不能
/// 带自定义头，挡在鉴权后面等于端点不可用。安全性由「只绑回环/内网」保证，
/// 不是由 token 保证。
pub fn stream_router(service: Arc<RelayService>) -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/stream/{room}", get(stream_handler))
        .route("/live", get(live_handler))
        .route("/api/relay/sessions", get(sessions_handler))
        .route("/api/relay/{room}/status", get(status_handler))
        .route("/api/relay/{room}/stop", post(stop_handler))
        .with_state(service)
}

/// 转推端点的公共前置检查：总开关（热生效）+ 可选访问令牌。
///
/// `/stream/{room}` 与 `/api/relay/*` 都在鉴权层外（播放器无法带自定义头），
/// 安全性由「默认关闭 + 回环/内网绑定 + 可选令牌」保证。
fn relay_guard(
    service: &RelayService,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Option<Response> {
    if !service.enabled() {
        return Some((StatusCode::SERVICE_UNAVAILABLE, "relay disabled").into_response());
    }
    let token = service.token();
    if token.is_empty() {
        return None;
    }
    let from_header = headers
        .get("x-auth-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| {
                    v.strip_prefix("Bearer ")
                        .or_else(|| v.strip_prefix("bearer "))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let provided = query.get("token").cloned().or(from_header);
    match provided {
        Some(t) if t == token => None,
        _ => Some((StatusCode::UNAUTHORIZED, "invalid relay token").into_response()),
    }
}

/// `GET /stream/{room}`：订阅并回放 FLV。
async fn stream_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = relay_guard(&service, &headers, &query) {
        return resp;
    }
    let sub = service.manager.subscribe(&room);
    respond_flv(&service, &room, sub)
}

/// `GET /live?platform=&url=`：全平台房间直转（Rex 模块用，未加入配置的房间）。
///
/// 内部会话键是 `ext:<platform>:<url>`，`EnginePlans` 识别该前缀后用临时
/// RoomConfig 走适配器探测+解析，不写配置/数据库。
async fn live_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = relay_guard(&service, &headers, &query) {
        return resp;
    }
    let platform = query
        .get("platform")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let url = query
        .get("url")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if platform.is_empty() || url.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing platform or url").into_response();
    }
    let key = format!("ext:{platform}:{url}");
    let sub = service.manager.subscribe(&key);
    respond_flv(&service, &key, sub)
}

/// 把一次订阅变成 HTTP-FLV 响应体（`/stream/{room}` 与 `/live` 共用）。
fn respond_flv(service: &Arc<RelayService>, room: &str, sub: Subscription) -> Response {
    let session_id = sub.session_id;
    if let Some(worker) = sub.new_worker {
        service.spawn_worker(room.to_string(), worker, session_id);
    }

    // 订阅计数必须随连接断开而减：不实现 Drop 守卫的话，客户端断开后
    // `connections` 永远不归零，`is_idle` 永远为假，worker 永不退出。
    let guard = UnsubscribeGuard {
        manager: Arc::clone(service.manager()),
        room: room.to_string(),
        session_id,
    };

    let manager = Arc::clone(service.manager());
    let prebuffer = sub.prebuffer;
    let mut rx = sub.rx;
    let body = axum::body::Body::from_stream(async_stream::stream! {
        let _guard = guard;
        for chunk in prebuffer {
            yield Ok::<_, std::io::Error>(bytes::Bytes::from((*chunk).clone()));
        }
        loop {
            match rx.recv().await {
                Ok(chunk) => yield Ok(bytes::Bytes::from((*chunk).clone())),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // 慢客户端被丢弃了几条：继续收，不中断连接。中断会让
                    // 播放器重连，重连后仍然慢，只会反复重连。
                    let _ = &manager;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    (
        [
            ("content-type", "video/x-flv"),
            ("cache-control", "no-cache, no-store"),
            ("access-control-allow-origin", "*"),
        ],
        body,
    )
        .into_response()
}

/// 断开连接时扣减订阅计数。
struct UnsubscribeGuard {
    manager: Arc<RelayManager>,
    room: String,
    session_id: u64,
}

impl Drop for UnsubscribeGuard {
    fn drop(&mut self) {
        self.manager.unsubscribe(&self.room, self.session_id);
    }
}

/// `GET /api/relay/sessions`。
async fn sessions_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = relay_guard(&service, &headers, &query) {
        return resp;
    }
    axum::Json(serde_json::json!({
        "port": service.port(),
        "sessions": service.sessions(),
    }))
    .into_response()
}

/// `GET /api/relay/{room}/status`（对齐参考 `/api/relay/{key}/status`）。
///
/// 单房间转推状态查询：不存在该房间会话返回 `found:false`，否则带状态名与连接数。
async fn status_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = relay_guard(&service, &headers, &query) {
        return resp;
    }
    let body = match service.manager.state(&room) {
        Some(state) => serde_json::json!({
            "found": true,
            "room": room,
            "state": state.as_str(),
            "connections": service.connection_count(&room),
        }),
        None => serde_json::json!({
            "found": false,
            "room": room,
        }),
    };
    axum::Json(body).into_response()
}

/// `POST /api/relay/{room}/stop`。
async fn stop_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if let Some(resp) = relay_guard(&service, &headers, &query) {
        return resp;
    }
    axum::Json(serde_json::json!({ "ok": service.stop(&room) })).into_response()
}

/// 懒启动监听：第一个订阅到来之前不绑端口。
///
/// 返回实际端口。`bind` 由 [`RelayConfig::effective_bind`] 给出，已在
/// `validate` 里保证是回环或内网地址。
pub async fn start_listener(service: Arc<RelayService>, bind: &str) -> Result<u16, std::io::Error> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let port = listener.local_addr()?.port();
    service.set_port(port);
    let router = stream_router(Arc::clone(&service));
    vigilrec_task::TaskSet::process_global().spawn("relay-listen", async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::warn!("转推监听退出：{e}");
        }
    });
    Ok(port)
}

/// 转推任务的工作目录（分片临时文件的落点），位于 `data/state/relay`。
///
/// 转推分片是可再生的运行态产物，不是凭据，所以归 `state/`。
pub fn work_dir(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("relay")
}

/// 从配置推断转推是否启用（`relay.enabled`）。
pub fn enabled(cfg: &vigilrec_config::Config) -> bool {
    cfg.relay.enabled
}

/// 从流计划取变体策略（供测试与外部复用）。
pub fn variant_of(plan: &StreamPlan) -> Option<VariantPolicy> {
    match plan {
        StreamPlan::Hls(h) => Some(h.variant),
        StreamPlan::Dash(d) => Some(d.variant),
        _ => None,
    }
}

/// 每个会话的互斥锁集合（避免同一房间被并发起两个 worker）。
pub struct StartGuard {
    inner: Mutex<HashSet<String>>,
}

impl Default for StartGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl StartGuard {
    /// 新建。
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashSet::new()),
        }
    }

    /// 尝试占位；已有同名则返 `false`。
    pub fn try_acquire(&self, room: &str) -> bool {
        self.inner.lock().insert(room.to_string())
    }

    /// 释放。
    pub fn release(&self, room: &str) {
        self.inner.lock().remove(room);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_state_and_connection_count_track_session() {
        let m = RelayManager::new();
        assert!(m.state("room").is_none(), "无会话时 state 为 None");
        let s = m.subscribe("room");
        assert!(m.state("room").is_some(), "订阅后有状态");
        assert_eq!(m.sessions().iter().filter(|(r, ..)| r == "room").count(), 1);
        m.unsubscribe("room", s.session_id);
        assert!(
            m.state("room").is_some(),
            "连接归零后会话仍在（待 worker remove）"
        );
        assert_eq!(m.sessions()[0].2, 0, "连接数归零");
    }

    #[test]
    fn subscribe_creates_only_one_worker() {
        let m = RelayManager::new();
        let a = m.subscribe("room");
        let b = m.subscribe("room");
        assert!(a.new_worker.is_some(), "首个订阅拿到 worker");
        assert!(b.new_worker.is_none(), "第二个订阅不拿 worker");
        assert_eq!(a.session_id, b.session_id);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn unsubscribe_is_scoped_to_the_session() {
        let m = RelayManager::new();
        let a = m.subscribe("room");
        let id = a.session_id;
        m.stop("room");
        let b = m.subscribe("room");
        assert_ne!(b.session_id, id, "停掉之后是新会话");
        // 旧会话的连接断开不能扣减新会话
        m.unsubscribe("room", id);
        assert_eq!(m.sessions()[0].2, 1, "新会话连接数不变");
    }

    #[test]
    fn idle_requires_zero_connections_and_elapsed_time() {
        let m = RelayManager::new();
        let s = m.subscribe("room");
        assert!(!m.is_idle("room", s.session_id, 0), "还有连接");
        m.unsubscribe("room", s.session_id);
        assert!(m.is_idle("room", s.session_id, 0), "零连接且阈值为 0");
        assert!(m.is_idle("gone", 1, 0), "会话不存在也算空闲");
    }

    #[test]
    fn push_only_lands_in_the_matching_session() {
        let m = RelayManager::new();
        let s = m.subscribe("room");
        m.push("room", s.session_id + 1, Arc::new(vec![1, 2, 3]), false);
        let again = m.subscribe("room");
        assert!(again.prebuffer.is_empty(), "ID 不匹配不落缓冲");
        m.push("room", s.session_id, Arc::new(vec![1, 2, 3]), false);
        let third = m.subscribe("room");
        assert_eq!(third.prebuffer.len(), 1);
    }

    #[test]
    fn state_transition_clears_the_buffer() {
        let m = RelayManager::new();
        let s = m.subscribe("room");
        m.push("room", s.session_id, Arc::new(vec![1u8; 10]), false);
        m.set_state("room", s.session_id, RelayState::Live);
        let again = m.subscribe("room");
        assert!(again.prebuffer.is_empty(), "状态跃迁清空预缓冲");
    }

    #[test]
    fn remove_is_scoped_and_clears_the_session() {
        let m = RelayManager::new();
        let a = m.subscribe("room");
        assert!(!m.remove("room", a.session_id + 1), "ID 不匹配不删");
        assert!(m.remove("room", a.session_id));
        assert!(m.is_empty());
        let b = m.subscribe("room");
        assert_ne!(b.session_id, a.session_id, "摘掉之后是新会话");
    }

    #[test]
    fn stop_removes_the_session() {
        let m = RelayManager::new();
        let _s = m.subscribe("room");
        assert!(m.stop("room"));
        assert!(m.is_empty());
        assert!(!m.stop("room"), "重复停不算成功");
    }

    #[test]
    fn start_guard_serialises_one_room() {
        let g = StartGuard::new();
        assert!(g.try_acquire("a"));
        assert!(!g.try_acquire("a"));
        assert!(g.try_acquire("b"));
        g.release("a");
        assert!(g.try_acquire("a"));
    }

    #[test]
    fn broadcast_reaches_subscribers() {
        let m = RelayManager::new();
        let mut s = m.subscribe("room");
        m.push("room", s.session_id, Arc::new(vec![9, 9]), true);
        let got = s.rx.try_recv().expect("收到广播");
        assert_eq!(*got, vec![9, 9]);
    }

    #[test]
    fn relay_state_names_are_stable() {
        assert_eq!(RelayState::Connecting.as_str(), "connecting");
        assert_eq!(RelayState::Live.as_str(), "live");
        assert_eq!(RelayState::Offline.as_str(), "offline");
        assert_eq!(RelayState::Error("x".into()).as_str(), "error");
    }

    #[test]
    fn input_format_follows_the_sniffed_container() {
        // TS：两个 188 字节间隔的同步字节
        let mut ts = vec![0u8; 376];
        ts[0] = 0x47;
        ts[188] = 0x47;
        assert_eq!(input_format(&ts), "mpegts");

        // fMP4：ftyp box
        let mut mp4 = vec![0u8; 32];
        mp4[4..8].copy_from_slice(b"ftyp");
        assert_eq!(input_format(&mp4), "mp4");

        // FLV
        assert_eq!(input_format(b"FLV\x01\x05"), "flv");

        // 未知按 mp4 试（猜错只会让 ffmpeg 报错退出，而 HLS 主流是 fMP4）
        assert_eq!(input_format(&[0u8; 16]), "mp4");
    }

    #[test]
    fn relay_outcome_reason_is_last_wins() {
        let o = RelayOutcome::default().reason("idle");
        assert_eq!(o.reason, "idle");
        let o = o.reason("stopped");
        assert_eq!(o.reason, "stopped");
    }
}
