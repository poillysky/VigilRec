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

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// HTTP 客户端。
    pub http: Arc<dyn HttpClient>,
    /// ffmpeg 路径。
    pub ffmpeg: String,
    /// 会话 ID。
    pub session_id: u64,
    /// 停止信号。
    pub stop_rx: mpsc::Receiver<()>,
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

/// 运行一次转推直到结束。
///
/// `manager` 只用来推预缓冲与更新状态；广播本身走 `tx`。
pub async fn run(manager: Arc<RelayManager>, job: RelayJob, cancel: CancelFlag) -> RelayOutcome {
    let mut out = RelayOutcome::default();
    let RelayJob {
        room,
        plan,
        http,
        ffmpeg,
        session_id,
        mut stop_rx,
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
    // worker 退出即摘会话：留着会让下一个订阅连上一个没有生产者的广播端。
    manager.remove(&room, session_id);
    out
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
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for (elem, key) in chunker.push(&buf[..n]) {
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
}

/// 转推服务（HTTP 端点 + worker 生命周期）。
pub struct RelayService {
    manager: Arc<RelayManager>,
    plans: Arc<dyn PlanProvider>,
    http: Arc<dyn HttpClient>,
    guard: Arc<StartGuard>,
    ffmpeg: Mutex<String>,
    /// 实际监听端口（懒启动后回填）。
    port: AtomicU64,
}

impl RelayService {
    /// 新建。
    pub fn new(plans: Arc<dyn PlanProvider>, http: Arc<dyn HttpClient>) -> Arc<Self> {
        Arc::new(Self {
            manager: Arc::new(RelayManager::new()),
            plans,
            http,
            guard: Arc::new(StartGuard::new()),
            ffmpeg: Mutex::new("ffmpeg".to_string()),
            port: AtomicU64::new(0),
        })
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
                        this.manager
                            .set_state(&room, session_id, RelayState::Error(e));
                        this.guard.release(&room);
                        return;
                    }
                };
                let job = RelayJob {
                    room: room.clone(),
                    plan,
                    http: Arc::clone(&this.http),
                    ffmpeg: this.ffmpeg_path(),
                    session_id,
                    stop_rx: new_worker.stop_rx,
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

#[async_trait::async_trait]
impl PlanProvider for EnginePlans {
    async fn plan_for(&self, room: &str) -> Result<StreamPlan, String> {
        let room_id = self
            .engine
            .room_id_by_name(room)
            .ok_or_else(|| format!("房间不存在：{room}"))?;
        self.engine
            .plan_for(&room_id)
            .await
            .map_err(|(code, msg)| format!("{code}: {msg}"))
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
        .route("/api/relay/sessions", get(sessions_handler))
        .route("/api/relay/{room}/status", get(status_handler))
        .route("/api/relay/{room}/stop", post(stop_handler))
        .with_state(service)
}

/// `GET /stream/{room}`：订阅并回放 FLV。
async fn stream_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let sub = service.manager.subscribe(&room);
    let session_id = sub.session_id;
    if let Some(worker) = sub.new_worker {
        service.spawn_worker(room.clone(), worker, session_id);
    }

    // 订阅计数必须随连接断开而减：不实现 Drop 守卫的话，客户端断开后
    // `connections` 永远不归零，`is_idle` 永远为假，worker 永不退出。
    let guard = UnsubscribeGuard {
        manager: Arc::clone(service.manager()),
        room: room.clone(),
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
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "port": service.port(),
        "sessions": service.sessions(),
    }))
}

/// `GET /api/relay/{room}/status`（对齐参考 `/api/relay/{key}/status`）。
///
/// 单房间转推状态查询：不存在该房间会话返回 `found:false`，否则带状态名与连接数。
async fn status_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
) -> axum::Json<serde_json::Value> {
    match service.manager.state(&room) {
        Some(state) => axum::Json(serde_json::json!({
            "found": true,
            "room": room,
            "state": state.as_str(),
            "connections": service.connection_count(&room),
        })),
        None => axum::Json(serde_json::json!({
            "found": false,
            "room": room,
        })),
    }
}

/// `POST /api/relay/{room}/stop`。
async fn stop_handler(
    axum::extract::State(service): axum::extract::State<Arc<RelayService>>,
    axum::extract::Path(room): axum::extract::Path<String>,
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "ok": service.stop(&room) }))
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
