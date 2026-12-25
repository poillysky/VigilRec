//! RTMP 直链录制驱动（`StreamPlan::Rtmp`）。
//!
//! ## 为什么用 ffmpeg
//!
//! RTMP 是复杂有状态协议（握手 / AMF / chunk stream / AV 分装），纯 Rust 实现成本高。
//! 本项目《架构与约束》§6.8 允许「ffmpeg 边界」用于取流兜底；RTMP 录制器在此边界内，
//! 用 `ffmpeg -i rtmp://... -c copy -f mpegts pipe:1` 作为**协议终结器**：
//!
//! - `-c copy` = 零转码、零 remux（仅换容器为 mpegts，便于流式读取与后续归档）；
//! - 输出到 stdout，Rust 按块读入 → [`SessionWriter`] 原样 append 为 `.ts`；
//! - 归档阶段由 `finalize` 统一以 `-c copy` 换封装为 mp4（与其它链同一条收尾路径）。
//! - 子进程可被停止信号（[`CancelFlag`]）中断（`kill` → 收尾）。
//!
//! 本模块是**录制器层**，不是适配器层——适配器（`generic`）只产出 [`RtmpPlan`]，
//! 不自己拉流（§3 约定）。
//!
//! ## 切分
//!
//! 与 FLV 一致：阈值（`max_duration` / `max_size_mb`）到点即封口当前 part，按
//! [`next_part_media_path`] 用**本片自己的开始时间**命名下一片。写入严格按
//! mpegts 188 字节包对齐：不足一个包的尾巴留到下一轮读/下一片，切点永远落在
//! 包边界，收尾可零转码直拼。
//! 新 part 会在第一字节写入前同步回调 [`PartHook`]，保证台账先于内容存在。
//!
//! ## 与 FLV 链的区别
//!
//! FLV 是 HTTP 连续字节流，要靠 `FlvSplicer` 续接时间戳、跨连接去重前导。
//! RTMP 由 ffmpeg 负责协议与时间戳，输出已是自洽的 mpegts 字节流：Rust 侧只做
//! 「按块读 → 原样落盘 → 判 stall / 阈值切分 / 取消收尾」，无需解析容器。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::{
    next_part_media_path, CancelFlag, Fragment, RunTracker, SessionWriter, SplitLimits,
    WriterConfig, WRITE_QUEUE_CAP,
};
use vigilrec_contract::{
    MediaEnd, PartBoundary, PartRef, PartSealed, Recovery, SplitReason, StreamEnd,
};
use vigilrec_media::sniff::{check_head, HeadContext, HeadVerdict};

/// 首片校验至少攒够 3 个完整 TS 包（同步字节 + PES 判定都需要）。
const TS_HEAD_MIN_BYTES: usize = 3 * TS_PACKET_BYTES;

/// `recorder.flv.rw_timeout_sec = 0` 时的内置读超时基线（秒）。
pub const DEFAULT_RW_TIMEOUT_SEC: u64 = 15;
/// 单次读缓冲（字节）。mpegts 流按 64KB 块读即可，与 FLV 链一致。
const READ_BUF_BYTES: usize = 64 * 1024;
/// mpegts 固定包长。切分只能落在包边界，否则两片都会损坏。
/// 复用 `media::ts` 的同一份常量（TS 包长 188 是同一物理事实，全项目唯一源）。
const TS_PACKET_BYTES: usize = vigilrec_media::ts::TS_PACKET_SIZE;

/// part 边界回调：在**第一字节写入前**同步调用，用于登记台账并触发滚动合并。
pub type PartHook = Box<dyn Fn(&PartBoundary) + Send + Sync>;

/// 平台重签回调：断流后重新解析房间，返回**带新 sign 的 RTMP 地址**。
///
/// CDN 对同一 sign 的重复连接基本必拒（`Cannot read RTMP handshake response`），
/// 所以同一 part 内续写必须换新 sign；只靠原 URL 重连会让单片在 4~8 秒就封口。
pub type RtmpRefresh = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// 一次 RTMP 录制任务的参数。
pub struct RtmpJob {
    /// `ffmpeg` 可执行路径（空串回落 `ffmpeg`）。
    pub ffmpeg_path: String,
    pub url: String,
    /// 代理地址（`http://host:port`，空串 = 直连）。
    ///
    /// RTMP 不走 HTTP 栈，`http_proxy` 环境变量与 `vigilrec-net` 的代理腿都
    /// 帮不上；这里由驱动自己起一条本地 CONNECT 隧道，再把 ffmpeg 指向
    /// `rtmp://127.0.0.1:<port>/...`，同时用 `-rtmp_tcurl` 保留原始域名
    /// （CDN 会校验 tcUrl，写成 127.0.0.1 会被直接拒）。
    pub proxy: String,
    /// part0 的落盘 mpegts 路径（`.ts`）。
    pub media: PathBuf,
    /// 读超时基线（`recorder.flv.rw_timeout_sec`，`0` = 内置 15s）。
    pub rw_timeout_sec: i64,
    /// 单 part 最长时长（秒，0=不限）。
    pub max_duration_sec: i64,
    /// 单 part 最大体积（MiB，0=不限）。
    pub max_size_mb: i64,
    /// part0 的开录时刻。
    pub started_ms: i64,
    /// 续录分片回调。
    pub on_part: Option<PartHook>,
    /// 断流重签回调（拿新 sign 后在同一 part 内续写）。
    pub refresh: Option<RtmpRefresh>,
    pub cancel: CancelFlag,
}

/// 录制结果。
#[derive(Debug)]
pub struct RtmpResult {
    pub bytes: u64,
    pub fragments: u64,
    /// 本次 run 的全部 part（part0 在前，按轮转顺序）。
    pub parts: Vec<PartRef>,
}

fn binary(path: &str) -> String {
    if path.trim().is_empty() {
        "ffmpeg".to_string()
    } else {
        path.trim().to_string()
    }
}

fn effective_rw_timeout_sec(cfg: i64) -> u64 {
    if cfg > 0 {
        cfg as u64
    } else {
        DEFAULT_RW_TIMEOUT_SEC
    }
}

fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

fn writer_cfg(path: &Path) -> WriterConfig {
    WriterConfig::new(path.to_path_buf())
        .without_tfdt_patch()
        .with_queue_cap(WRITE_QUEUE_CAP)
}

/// 首次切分前把未带 `-Pnn` 的 part0 就地改名成 `-P01`（媒体 + `.idx`）。
///
/// 只在关闭合并的单片模板下发生；开启合并时 part0 本来就是 `-P01`。
fn promote_part0_path(part0: &mut PartRef) {
    let raw = part0
        .media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if vigilrec_state::layout::strip_part_suffix(raw) != raw {
        return;
    }
    let dir = part0
        .media_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let ext = part0
        .media_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("ts");
    let media = dir.join(format!("{raw}-P01.{ext}"));
    let index = vigilrec_state::layout::index_path(&media);
    if let Err(e) = std::fs::rename(&part0.media_path, &media) {
        tracing::warn!(
            error = %e,
            path = %part0.media_path.display(),
            "part0 改名 -P01 失败，首个续片编号仍从 P02 起"
        );
        return;
    }
    let _ = std::fs::rename(&part0.index_path, &index);
    part0.media_path = media;
    part0.index_path = index;
}

/// 拉起 ffmpeg：rtmp 输入 → mpegts 到 stdout。
fn spawn_ffmpeg(
    ffmpeg: &str,
    url: &str,
    rw_timeout: Duration,
    tcurl: Option<&str>,
) -> std::io::Result<tokio::process::Child> {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args([
            "-rw_timeout",
            &((rw_timeout.as_micros()) as u64).to_string(),
        ]);
    if let Some(t) = tcurl {
        cmd.args(["-rtmp_tcurl", t]);
    }
    cmd.args(["-i", url])
        .args(["-c", "copy", "-f", "mpegts", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.spawn()
}

/// 解析 `rtmp://host[:port]/app/stream[?query]`。
///
/// 返回 `(host, port, path_query, tc_url)`。`path_query` 必须原样保留 query
/// （CDN 的 `sign`/`expire` 都在里面），`tc_url` 只到 `/{app}`。
fn parse_rtmp(url: &str) -> Option<(String, u16, String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "rtmp" {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 1935),
    };
    if host.is_empty() || path.is_empty() {
        return None;
    }
    let app = path.trim_start_matches('/').split('/').next().unwrap_or("");
    Some((
        host.to_string(),
        port,
        path.to_string(),
        format!("rtmp://{host}:{port}/{app}"),
    ))
}

/// 解析 `http://[user:pass@]host:port`，返回 `(host, port, 认证串)`。
///
/// 代理配置非法属于确定性配置错误（`Fatal`），类别在产生点直接给出。
fn parse_proxy(raw: &str) -> Result<(String, u16, Option<String>), StreamEnd> {
    let s = raw.trim();
    let rest = s.strip_prefix("http://").ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "rtmp_proxy",
            format!("RTMP 代理暂只支持 http CONNECT：{s}"),
        )
    })?;
    let rest = rest.trim_end_matches('/');
    let (auth, hostport) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(a.to_string()), h),
        None => (None, rest),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "rtmp_proxy",
                    format!("RTMP 代理端口非法：{s}"),
                )
            })?,
        ),
        None => (hostport.to_string(), 8080),
    };
    if host.is_empty() {
        return Err(StreamEnd::infra(
            MediaEnd::Fatal,
            "rtmp_proxy",
            format!("RTMP 代理主机为空：{s}"),
        ));
    }
    Ok((host, port, auth))
}

/// 标准 base64（代理认证用，避免为 20 行编码新增依赖）。
fn base64(raw: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = raw.as_bytes();
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = u32::from(c[0]) << 16
            | u32::from(c.get(1).copied().unwrap_or(0)) << 8
            | u32::from(c.get(2).copied().unwrap_or(0));
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 本地 CONNECT 隧道：`127.0.0.1:<port>` ↔ 代理 ↔ RTMP 源站。
///
/// 每个入站连接单独 CONNECT，代理不可用时该连接直接失败，不影响其它连接。
struct Tunnel {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Tunnel {
    async fn start(proxy: &str, host: &str, port: u16) -> Result<Self, StreamEnd> {
        let (phost, pport, auth) = parse_proxy(proxy)?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "rtmp_proxy",
                format!("本地隧道监听失败：{e}"),
            )
        })?;
        let local_port = listener
            .local_addr()
            .map_err(|e| {
                StreamEnd::infra(
                    MediaEnd::Fatal,
                    "rtmp_proxy",
                    format!("取本地端口失败：{e}"),
                )
            })?
            .port();
        let (tx, mut rx) = oneshot::channel::<()>();
        let target = host.to_string();
        let task = vigilrec_task::TaskSet::process_global().spawn("rtmp-tunnel-accept", async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut inbound, _)) = accepted else { break };
                        let (host, auth, phost) =
                            (target.clone(), auth.clone(), phost.clone());
                        vigilrec_task::TaskSet::process_global().spawn(
                            "rtmp-tunnel-conn",
                            async move {
                            let Ok(mut up) = TcpStream::connect((phost.as_str(), pport)).await else {
                                return;
                            };
                            let mut req = format!(
                                "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n"
                            );
                            if let Some(a) = auth {
                                req.push_str("Proxy-Authorization: Basic ");
                                req.push_str(&base64(&a));
                                req.push_str("\r\n");
                            }
                            req.push_str("\r\n");
                            if up.write_all(req.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut buf = [0u8; 1024];
                            let mut head = Vec::new();
                            loop {
                                match up.read(&mut buf).await {
                                    Ok(0) => return,
                                    Ok(n) => {
                                        head.extend_from_slice(&buf[..n]);
                                        if head.windows(4).any(|w| w == b"\r\n\r\n") {
                                            break;
                                        }
                                        if head.len() > 16 * 1024 {
                                            return;
                                        }
                                    }
                                    Err(_) => return,
                                }
                            }
                            let ok = head.starts_with(b"HTTP/1.1 200")
                                || head.starts_with(b"HTTP/1.0 200");
                            if !ok {
                                tracing::warn!("RTMP 代理 CONNECT 被拒");
                                return;
                            }
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut up).await;
                            },
                        );
                    }
                }
            }
        });
        Ok(Self {
            port: local_port,
            shutdown: Some(tx),
            task: Some(task),
        })
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

/// 跑一条 RTMP 录制。
///
/// 一次 ffmpeg 进程一直读到 EOF / stall / 取消；**不再按 `poll_interval` 窗口
/// 收尾**——那会让每次调度只录 1.2 秒，切分阈值永远到不了。阈值切分在进程内
/// 完成，进程结束后由调度器拉起下一轮（续录）。
///
/// 语义对齐 FLV 链：**单次连接读失败不算录制失败**，交给调度器重连；
/// 只有「一个字节都没写出来」时按错误返回，让上层走错误分类（重试/退避）。
///
/// 结束类别（下播/瞬时/真故障）由每个产生点当场给出，编排层不再按码反查。
/// 单轮至少写出 16 KiB 有效 TS 才算健康；几个字节就断不能清零失败预算。
const MIN_HEALTHY_ROUND_BYTES: u64 = 16 * 1024;

fn round_is_healthy(round_bytes: u64) -> bool {
    round_bytes >= MIN_HEALTHY_ROUND_BYTES
}

pub async fn record_rtmp(job: RtmpJob) -> Result<RtmpResult, StreamEnd> {
    // 现场排障：把平台给的原始地址与出口腿记一次，才能区分「CDN 拒 IP」和
    // 「我们连错地址」。每场 run 只打一条，不刷屏。
    tracing::info!(url = %job.url, proxy = %job.proxy, "RTMP 开始连接");
    let rw_sec = effective_rw_timeout_sec(job.rw_timeout_sec);
    let stall = Duration::from_secs(rw_sec);
    let ffmpeg = binary(&job.ffmpeg_path);

    // 需要代理时先起本地 CONNECT 隧道：ffmpeg 只看到 127.0.0.1，但 tcUrl 必须
    // 保留原始域名——CDN 会校验 tcUrl，写成 127.0.0.1 会在握手阶段被拒。
    let (mut input_url, tcurl, _tunnel, tunnel_target) = match parse_rtmp(&job.url) {
        Some((host, port, path, tcurl)) if !job.proxy.trim().is_empty() => {
            let tunnel = Tunnel::start(&job.proxy, &host, port).await?;
            let tun_port = tunnel.port;
            let local = format!("rtmp://127.0.0.1:{tun_port}{path}");
            (
                local,
                Some(tcurl),
                Some(tunnel),
                Some((host, port, tun_port)),
            )
        }
        _ => (job.url.clone(), None, None, None),
    };

    if let Some(parent) = job.media.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            StreamEnd::storage(
                MediaEnd::Fatal,
                "io_failed",
                format!("创建目录失败 {}: {e}", parent.display()),
            )
            .with_recovery(Recovery::PausePermanent)
        })?;
    }
    // 首片文件延迟到**首个合法 TS 块通过片首校验后**再创建：ffmpeg 立刻退出
    // 或只吐垃圾字节时不会留下 0 字节 P01，保证第一个有内容的分片就是 P01。
    let mut writer: Option<SessionWriter> = None;

    let limits = SplitLimits::from_config(job.max_duration_sec, job.max_size_mb);
    let mut tracker = RunTracker::new(0, job.started_ms, limits);
    let mut parts = vec![PartRef {
        run_id: 0,
        part_no: 0,
        media_path: job.media.clone(),
        index_path: vigilrec_state::layout::index_path(&job.media),
        started_ms: job.started_ms,
        container: "ts".to_string(),
    }];

    let mut total_bytes = 0u64;
    let mut total_fragments = 0u64;
    let mut seq = 0u64;
    let mut written_any = false;
    // part0 的首块是否已经通过 TS 片首校验（重连后新流重新校验）。
    let mut head_checked = false;

    // 单次 ffmpeg 连接断流很常见（CDN 主动断 / 代理抖动）。必须像 FLV 一样
    // **在同一个 part 内重连续写**：每次断流就 final_seal 会让 max_duration
    // 阈值永远到不了，产出 4~8s 的碎片，滚动合并校验（期望阈值+容差）也会反复失败。
    let mut buf = vec![0u8; READ_BUF_BYTES];
    let mut empty_rounds = 0u32;
    let result: Result<(), StreamEnd> = 'outer: {
        loop {
            if job.cancel.is_cancelled() {
                break;
            }
            let mut child = match spawn_ffmpeg(&ffmpeg, &input_url, stall, tcurl.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    break 'outer Err(StreamEnd::infra(
                        MediaEnd::Fatal,
                        "rtmp_spawn",
                        format!("启动 {ffmpeg} 失败: {e}"),
                    ));
                }
            };
            // stderr 必须有读者：管道写满会让 ffmpeg 卡在日志输出上，表现为流突然停住。
            if let Some(mut err) = child.stderr.take() {
                vigilrec_task::TaskSet::process_global().spawn("rtmp-ffmpeg-stderr", async move {
                    let mut s = String::new();
                    let _ = err.read_to_string(&mut s).await;
                    let s = s.trim();
                    if !s.is_empty() {
                        let head: String = s.chars().take(800).collect();
                        tracing::warn!(stderr = %head, "RTMP ffmpeg 退出输出");
                    }
                });
            }
            let mut stdout = match child.stdout.take() {
                Some(s) => s,
                None => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    break 'outer Err(StreamEnd::infra(
                        MediaEnd::Fatal,
                        "rtmp_io",
                        "ffmpeg 未产出 stdout",
                    ));
                }
            };
            let mut pending: Vec<u8> = Vec::with_capacity(READ_BUF_BYTES + TS_PACKET_BYTES);
            // 全平台音轨闸门（提前拦截）：累积前 256 KiB TS 字节解析 PAT/PMT，
            // 确认存在音频 PID；明确无音频直接报错收工，不写无音频文件。
            const AUDIO_PROBE_LIMIT: usize = 256 * 1024;
            let mut audio_probe: Vec<u8> = Vec::new();
            let mut audio_checked = false;
            let mut audio_confirmed = false;
            let mut last_tick = now_ms();
            let round_start = last_tick;
            let mut round_bytes = 0u64;
            loop {
                if job.cancel.is_cancelled() {
                    break;
                }
                let read = tokio::select! {
                    r = tokio::time::timeout(stall, tokio::io::AsyncReadExt::read(&mut stdout, &mut buf)) => r,
                    _ = job.cancel.cancelled() => break,
                };
                match read {
                    Ok(Ok(0)) => break, // EOF：ffmpeg 结束
                    Ok(Ok(n)) => {
                        // 音频闸门：PAT/PMT 出现后立即判定，无音频 PID 直接失败。
                        if !audio_checked && audio_probe.len() < AUDIO_PROBE_LIMIT {
                            let take = (AUDIO_PROBE_LIMIT - audio_probe.len()).min(n);
                            audio_probe.extend_from_slice(&buf[..take]);
                            match vigilrec_media::audio::ts_audio_track_present(&audio_probe) {
                                Some(true) => {
                                    audio_checked = true;
                                    audio_confirmed = true;
                                    audio_probe.clear();
                                }
                                Some(false) => {
                                    tracing::error!(
                                        bytes = audio_probe.len(),
                                        "RTMP 流 PMT 无音频 PID，拒绝录制无音频文件"
                                    );
                                    break 'outer Err(StreamEnd::infra(
                                        MediaEnd::Fatal,
                                        "rtmp.missing_audio",
                                        "RTMP 流缺少音频轨（PMT 无音频 PID），拒绝录制无音频文件"
                                            .to_string(),
                                    ));
                                }
                                None => {
                                    if audio_probe.len() >= AUDIO_PROBE_LIMIT {
                                        // 窗口内一直没解析到 PAT/PMT：无法确认音频轨，
                                        // 绝不先写文件再赌封口阶段兜底。
                                        tracing::error!(
                                            bytes = audio_probe.len(),
                                            "RTMP 流首段未解析到 PAT/PMT，无法确认音频轨"
                                        );
                                        break 'outer Err(StreamEnd::infra(
                                            MediaEnd::Fatal,
                                            "rtmp.missing_audio",
                                            "RTMP 流无法确认音频轨（首段无 PAT/PMT），拒绝录制无音频文件"
                                                .to_string(),
                                        ));
                                    }
                                }
                            }
                        }
                        // 只写完整 TS 包；不足一包的尾巴留到下一次读（或下一片开头），
                        // 保证轮转点永远在 188 字节边界上。
                        pending.extend_from_slice(&buf[..n]);
                        // 音频轨未确认前只缓冲不建文件：文件一旦出现就同时带音轨。
                        if !audio_confirmed {
                            continue;
                        }
                        // part0 首块校验：ffmpeg 正常输出一定是合法 mpegts；若拿到
                        // 错误响应/垃圾字节，宁可把本片留成 0 字节由合并侧清理，
                        // 也不写出一个不可播的 `.ts`。轮转片天然接着合法流，不重复判。
                        if !head_checked && parts.len() == 1 {
                            if pending.len() < TS_HEAD_MIN_BYTES {
                                continue;
                            }
                            let verdict = check_head(&pending[..], HeadContext::Ts);
                            if verdict != HeadVerdict::Playable {
                                tracing::warn!(
                                    bytes = pending.len(),
                                    ?verdict,
                                    "RTMP 片首不是合法 TS，本片作废"
                                );
                                break 'outer Err(StreamEnd::infra(
                                    MediaEnd::Fatal,
                                    "rtmp_decode",
                                    format!("片首不是合法 TS（{verdict:?}）"),
                                ));
                            }
                            head_checked = true;
                            // 首块已确认是合法 mpegts：此刻才创建 P01 文件。
                            if writer.is_none() {
                                writer = Some(
                                    SessionWriter::spawn(writer_cfg(&job.media)).map_err(|e| {
                                        StreamEnd::storage(
                                            MediaEnd::Fatal,
                                            "io_failed",
                                            format!("打开写线程失败 {}: {e}", job.media.display()),
                                        )
                                        .with_recovery(Recovery::PausePermanent)
                                    })?,
                                );
                            }
                        }
                        let aligned = pending.len() / TS_PACKET_BYTES * TS_PACKET_BYTES;
                        if aligned == 0 {
                            continue;
                        }
                        let chunk: Vec<u8> = pending.drain(..aligned).collect();
                        let Some(w) = writer.as_ref() else {
                            break 'outer Err(StreamEnd::infra(
                                MediaEnd::Fatal,
                                "rtmp_io",
                                "写线程已关闭",
                            ));
                        };
                        if !w.try_send(Fragment::media(seq, 0, chunk)) {
                            // 写队列满或写线程已死：本轮停，下轮重试。
                            tracing::warn!("RTMP 写队列满/写线程已死，本轮中止");
                            break;
                        }
                        seq = seq.saturating_add(1);
                        total_bytes = total_bytes.saturating_add(aligned as u64);
                        total_fragments = total_fragments.saturating_add(1);
                        round_bytes = round_bytes.saturating_add(aligned as u64);
                        written_any = true;

                        // 时长按墙钟累计：mpegts 不解析容器，墙钟是唯一可用口径。
                        // 零间隔块（同一毫秒内突发多块）只能加字节：否则
                        // `add_fragment(0, n)` 会按速率二次折算时长，切分点提前。
                        let now = now_ms();
                        let elapsed = ((now - last_tick).max(0) as f64) / 1000.0;
                        last_tick = now;
                        if elapsed > 0.0 {
                            tracker.add_fragment(elapsed, aligned as u64);
                        } else {
                            tracker.add_bytes(aligned as u64);
                        }
                        if tracker.should_split() {
                            if let Some(w) = writer.take() {
                                let _ = w.finish();
                            }
                            // 关闭合并时 part0 走单片模板、名字里没有 `-Pnn`：
                            // 先就地改名 `-P01`，避免首个续片拼成 `-P02`（编号空档）。
                            if parts.len() == 1 {
                                if let Some(part0) = parts.first_mut() {
                                    promote_part0_path(part0);
                                }
                            }
                            // seal 会清零本片计数，所以先把封口信息取出来。
                            let sealed = parts.last().map(|prev| PartSealed {
                                run_id: prev.run_id,
                                part_no: prev.part_no,
                                media_path: prev.media_path.clone(),
                                index_path: prev.index_path.clone(),
                                started_ms: prev.started_ms,
                                ended_ms: now,
                                bytes: tracker.part_bytes(),
                                duration_ms: (tracker.part_duration_sec().max(0.0) * 1000.0) as u64,
                                container: prev.container.clone(),
                                split_reason: SplitReason::Threshold,
                            });
                            let part_no = tracker.seal(now);
                            let next = next_part_media_path(&job.media, now, part_no);
                            match SessionWriter::spawn(writer_cfg(&next)) {
                                Ok(w) => {
                                    let info = PartRef {
                                        run_id: 0,
                                        part_no,
                                        media_path: next.clone(),
                                        index_path: vigilrec_state::layout::index_path(&next),
                                        started_ms: now,
                                        container: "ts".to_string(),
                                    };
                                    // 先登记再开写：滚动合并/清理都靠台账发现这一片。
                                    if let (Some(sealed), Some(hook)) =
                                        (sealed, job.on_part.as_ref())
                                    {
                                        hook(&PartBoundary::rotate(sealed, info.clone()));
                                    }
                                    parts.push(info);
                                    writer = Some(w);
                                    seq = 0;
                                }
                                Err(e) => {
                                    tracing::error!(
                                        error = %e,
                                        path = %next.display(),
                                        "RTMP 切分开新文件失败，结束录制"
                                    );
                                    break 'outer Err(StreamEnd::storage(
                                        MediaEnd::Fatal,
                                        "io_failed",
                                        format!("切分开新文件失败 {}: {e}", next.display()),
                                    )
                                    .with_recovery(Recovery::PausePermanent));
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "RTMP 读取中断");
                        break;
                    }
                    Err(_) => {
                        // stall：超过 stall 无数据，判连接死亡。
                        tracing::warn!("RTMP 连续 {rw_sec} 秒无数据，判连接停滞");
                        break;
                    }
                }
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
            if job.cancel.is_cancelled() {
                break;
            }
            // 残包（<188B）必须丢弃：重连后的新流从包边界开始，保留尾巴会让后续
            // 整条 TS 流错位。每轮最多损失 187 字节，可忽略。
            pending.clear();
            tracing::info!(
                round_bytes,
                round_span_ms = now_ms().saturating_sub(round_start),
                part_sec = tracker.part_duration_sec(),
                "RTMP 单轮连接结束"
            );
            // 有效媒体量才算健康：只吐出 1 个 TS 包就断的「假活跃轮」不能清零预算、
            // 也不能跳过重签，否则会拿死 sign 无限重连空转。
            if round_is_healthy(round_bytes) {
                empty_rounds = 0;
                written_any = true;
            } else {
                empty_rounds = empty_rounds.saturating_add(1);
                // 失败轮（空轮或微量即断轮）都触发重签刷新；拿新 sign 后在同一 part 内续写。
                if let Some(refresh) = &job.refresh {
                    match refresh().await {
                        Ok(new_url) => {
                            if let Some((h, p, path, _)) = parse_rtmp(&new_url) {
                                match &tunnel_target {
                                    Some((host, port, tun_port)) => {
                                        if h == *host && p == *port {
                                            input_url =
                                                format!("rtmp://127.0.0.1:{tun_port}{path}");
                                            tracing::info!("RTMP 断流重签成功，同一 part 续写");
                                        } else {
                                            // 旧本地隧道只通旧 CDN 节点，继续打它必然失败；
                                            // 直接改用新 URL 尝试新节点，由失败预算与退避兜底。
                                            input_url = new_url.clone();
                                            tracing::warn!(
                                                %host,
                                                new_host = %h,
                                                "RTMP 重签换了 CDN 节点，旧隧道不可复用，改用新地址直连重试"
                                            );
                                        }
                                    }
                                    None => {
                                        input_url = new_url;
                                        tracing::info!("RTMP 断流重签成功，同一 part 续写");
                                    }
                                }
                            }
                        }
                        Err(e) => tracing::warn!(error = %e, "RTMP 断流重签失败"),
                    }
                }
                if empty_rounds >= 6 {
                    // 连续坏轮属于可恢复抖动（网络/CDN 拒握手），报 Transient 让调度退避重试，
                    // 不判 Fatal/PermanentError 永久打死房间。
                    break 'outer Err(StreamEnd::infra(
                        MediaEnd::Transient,
                        "rtmp_idle",
                        format!("RTMP 连续 {empty_rounds} 轮未拿到有效媒体: {}", job.url),
                    ));
                }
            }
            // 断流后在同一 part 内重连（对齐 FLV），不把 4~8s 的断流封成新片。
            // 空轮按指数退避：CDN 对短时间内的连续连接会直接拒握手，
            // 固定 800ms 会把它彻底拉黑，越重连越连不上。
            let backoff_ms = 800u64.saturating_mul(1u64 << empty_rounds.min(4));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                _ = job.cancel.cancelled() => break,
            }
        }
        if written_any || job.cancel.is_cancelled() {
            Ok(())
        } else {
            Err(StreamEnd::infra(
                MediaEnd::Transient,
                "rtmp_idle",
                format!("RTMP 未写出任何字节: {}", job.url),
            ))
        }
    };

    if let Some(w) = writer.take() {
        let _ = w.finish();
    }
    // 收尾：最后一片发封口事件，台账里它才不会永远停在 Recording。
    // Err 路径也要发（有字节时）：否则最后一片 ended_at 为空，被 merge 过滤掉。
    if result.is_ok() || tracker.part_bytes() > 0 {
        if let (Some(last), Some(hook)) = (parts.last(), job.on_part.as_ref()) {
            let ended = now_ms();
            let sealed = PartSealed {
                run_id: last.run_id,
                part_no: last.part_no,
                media_path: last.media_path.clone(),
                index_path: last.index_path.clone(),
                started_ms: last.started_ms,
                ended_ms: ended,
                bytes: tracker.part_bytes(),
                duration_ms: (tracker.part_duration_sec().max(0.0) * 1000.0) as u64,
                container: last.container.clone(),
                split_reason: SplitReason::Interrupted,
            };
            hook(&PartBoundary::final_seal(sealed));
        }
    }
    result.map(|_| RtmpResult {
        bytes: total_bytes,
        fragments: total_fragments,
        parts,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn trickle_rounds_are_not_healthy() {
        assert!(!round_is_healthy(0));
        assert!(
            !round_is_healthy(188),
            "1 个 TS 包就断属假活跃，不能清零预算"
        );
        assert!(!round_is_healthy(16 * 1024 - 188));
        assert!(round_is_healthy(16 * 1024));
    }

    #[test]
    fn parse_rtmp_keeps_query_and_builds_tcurl() {
        let (host, port, path, tcurl) =
            parse_rtmp("rtmp://pp1.cdnsi.com/live/501_abc_GC?expire=1&sign=2").unwrap();
        assert_eq!(host, "pp1.cdnsi.com");
        assert_eq!(port, 1935);
        assert_eq!(path, "/live/501_abc_GC?expire=1&sign=2");
        assert_eq!(tcurl, "rtmp://pp1.cdnsi.com:1935/live");
    }

    #[test]
    fn parse_rtmp_explicit_port() {
        let (host, port, _, tcurl) = parse_rtmp("rtmp://a.example:1936/app/stream").unwrap();
        assert_eq!(host, "a.example");
        assert_eq!(port, 1936);
        assert_eq!(tcurl, "rtmp://a.example:1936/app");
    }

    #[test]
    fn parse_rtmp_rejects_non_rtmp() {
        assert!(parse_rtmp("http://x/y").is_none());
        assert!(parse_rtmp("rtmp://host").is_none());
    }

    #[test]
    fn parse_proxy_variants() {
        assert_eq!(
            parse_proxy("http://192.168.2.88:7893").unwrap(),
            ("192.168.2.88".to_string(), 7893, None)
        );
        assert_eq!(
            parse_proxy("http://u:p@1.2.3.4:8080/").unwrap(),
            ("1.2.3.4".to_string(), 8080, Some("u:p".to_string()))
        );
        assert!(parse_proxy("socks5://1.2.3.4:1080").is_err());
    }

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64("u:p"), "dTpw");
        assert_eq!(base64("user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64("a"), "YQ==");
    }
}
