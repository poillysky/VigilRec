//! 统一 TS staging 写入器：把 HLS/DASH fMP4 与 FLV 实时转封装为 MPEG-TS。
//!
//! - HLS/DASH 源本来就是 TS 时直接透传，零转封；
//! - fMP4 / FLV 走旁路 ffmpeg 子进程（`-c copy` 零转码、`-f mpegts`），
//!   输入/输出线程解耦，不阻塞收流主循环；
//! - 最终媒体字节仍交给 `SessionWriter` 做顺序写盘、进度与 `.idx`。

use std::io::{Read, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use vigilrec_media::fmp4::{patch_tfdt_with_scales, track_scales, TrackScale};
use vigilrec_media::sniff::{sniff_head, ContainerKind};

use crate::writer::{
    Fragment, FragmentKind, ProgressCounters, SessionWriter, WriteSummary, WriterConfig,
    WriterProgress,
};

/// TS staging 输入类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsInputKind {
    /// HLS/DASH：首片自行识别 TS（透传）或 fMP4（转封）。
    Auto,
    /// FLV 直链：输入 FLV 字节流。
    Flv,
}

/// SessionRunner 写盘抽象：普通 SessionWriter 与实时转 TS 的 TsWriter 同接口。
pub trait PartWriter: Send {
    fn try_send(&self, frag: Fragment) -> bool;
    fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool;
    fn progress(&self) -> WriterProgress;
    fn progress_handle(&self) -> Arc<ProgressCounters>;
    fn take_error(&self) -> Option<String>;
    fn finish(self: Box<Self>) -> Option<WriteSummary>;
}

impl PartWriter for SessionWriter {
    fn try_send(&self, frag: Fragment) -> bool {
        SessionWriter::try_send(self, frag)
    }

    fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool {
        SessionWriter::send_wait(self, frag, wait_ms)
    }

    fn progress(&self) -> WriterProgress {
        SessionWriter::progress(self)
    }

    fn progress_handle(&self) -> Arc<ProgressCounters> {
        SessionWriter::progress_handle(self)
    }

    fn take_error(&self) -> Option<String> {
        SessionWriter::take_error(self)
    }

    fn finish(self: Box<Self>) -> Option<WriteSummary> {
        (*self).finish()
    }
}

/// 转封子进程 stdin 前的输入队列容量（按 FLV tag/分片条数计）。
///
/// 旧值 64 在冷启动时会顶满：FLV 读循环一次从网络缓冲（默认 256KB）解析出
/// 几十~上百个 tag，而 ffmpeg 刚 spawn 尚未读 stdin（静态新版二进制冷启动可到
/// 数百毫秒），64 槽 + 64KB 管道缓冲装不下一个 batch，FLV 写侧等 500ms 后就会
/// 丢掉 tag 并在日志告警。512 槽可吸收多轮启动 burst（典型 2~5KB/tag，约
/// 1~2.5MB 缓冲；高码率 30KB/tag 时约 15MB），启动期不丢数据。
const REMUX_INPUT_QUEUE_CAP: usize = 512;

enum Mode {
    Undecided,
    Passthrough,
    Remux(RemuxPipe),
}

struct State {
    mode: Mode,
    scales: Vec<TrackScale>,
    duration_ms: u64,
    /// 当前 fMP4 init 字节，用于识别重复/变化 EXT-X-MAP。
    init: Option<Vec<u8>>,
    /// tfdt 补丁失败（v0 溢出等）已告警过，避免每片刷屏。
    tfdt_warned: bool,
}

struct RemuxPipe {
    tx: Option<SyncSender<Vec<u8>>>,
    input: Option<JoinHandle<()>>,
    output: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
    stderr_text: Arc<Mutex<String>>,
    /// 输入端首个媒体分片的清单时间轴位置，透传给输出 `.idx` 首行。
    timeline_start: Arc<Mutex<Option<Option<u64>>>>,
}

/// 统一 TS 写入器。
pub struct TsWriter {
    inner: Arc<Mutex<Option<SessionWriter>>>,
    progress: Arc<ProgressCounters>,
    ffmpeg: String,
    kind: TsInputKind,
    patch_tfdt: bool,
    out_seq: Arc<AtomicU64>,
    state: Mutex<State>,
    /// 启动转封进程失败等致命错误（只写一次，由 take_error 消费）。
    fatal: Mutex<Option<String>>,
}

impl TsWriter {
    /// 启动写入器；媒体文件本身仍由内层 SessionWriter 延迟到首字节写出时创建。
    pub fn spawn(
        cfg: WriterConfig,
        ffmpeg: impl Into<String>,
        kind: TsInputKind,
    ) -> std::io::Result<Self> {
        let inner_cfg = WriterConfig {
            media_path: cfg.media_path.clone(),
            index_path: cfg.index_path.clone(),
            patch_tfdt: cfg.patch_tfdt,
            queue_cap: cfg.queue_cap,
        };
        let writer = SessionWriter::spawn(inner_cfg)?;
        let progress = writer.progress_handle();
        let ffmpeg = ffmpeg.into();
        let ffmpeg = if ffmpeg.trim().is_empty() {
            "ffmpeg".to_string()
        } else {
            ffmpeg
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(writer))),
            progress,
            ffmpeg,
            kind,
            patch_tfdt: cfg.patch_tfdt,
            out_seq: Arc::new(AtomicU64::new(0)),
            state: Mutex::new(State {
                mode: Mode::Undecided,
                scales: Vec::new(),
                duration_ms: 0,
                init: None,
                tfdt_warned: false,
            }),
            fatal: Mutex::new(None),
        })
    }

    fn set_fatal(&self, msg: String) {
        if let Ok(mut g) = self.fatal.lock() {
            g.get_or_insert(msg);
        }
    }

    /// 入队一个分片；队列满或转封进程异常时返回 false（调用方重试/判错）。
    pub fn try_send(&self, mut frag: Fragment) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.mode, Mode::Undecided) {
            if self.kind == TsInputKind::Flv {
                if let Err(e) = self.start_remux(&mut st, "flv") {
                    tracing::error!(error = %e, "启动 FLV→TS 转封进程失败");
                    self.set_fatal(format!("启动 FLV→TS 转封进程失败：{e}"));
                    return false;
                }
            } else {
                match frag.kind {
                    FragmentKind::Init => {
                        // fMP4 init：启动 mp4 解复用→TS 转封，透传不可能带 init。
                        if let Err(e) = self.start_remux(&mut st, "mp4") {
                            tracing::error!(error = %e, "启动 fMP4→TS 转封进程失败");
                            self.set_fatal(format!("启动 fMP4→TS 转封进程失败：{e}"));
                            return false;
                        }
                    }
                    FragmentKind::Media => {
                        // ID3 前导的 TS 分片首字节不是 0x47，`sniff_head` 认不出，
                        // 用容错扫描兜住，否则会被误当 fMP4 送进 `-f mp4` 转封必败。
                        if sniff_head(&frag.bytes) == ContainerKind::Ts
                            || vigilrec_media::sniff::looks_like_ts_bytes(&frag.bytes)
                        {
                            st.mode = Mode::Passthrough;
                        } else if let Err(e) = self.start_remux(&mut st, "mp4") {
                            tracing::error!(error = %e, "启动 fMP4→TS 转封进程失败");
                            self.set_fatal(format!("启动 fMP4→TS 转封进程失败：{e}"));
                            return false;
                        }
                    }
                }
            }
        }
        if matches!(st.mode, Mode::Passthrough) {
            drop(st);
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            return inner.as_ref().is_some_and(|w| w.try_send(frag));
        }
        if !matches!(st.mode, Mode::Remux(_)) {
            return false;
        }
        // fMP4 分片先打 tfdt 补丁，保证转封后时间轴连续。
        if frag.kind == FragmentKind::Init {
            if self.kind == TsInputKind::Auto {
                if st.init.as_deref() == Some(frag.bytes.as_slice()) {
                    // 同一 EXT-X-MAP 重复 init：不能再次塞进同一个 mp4 解复用流。
                    return true;
                }
                if st.init.is_some() {
                    // init 变化（换轨/换编码）：重建转封进程，输出继续 append 到同一 TS。
                    let old = std::mem::replace(&mut st.mode, Mode::Undecided);
                    if let Mode::Remux(pipe) = old {
                        join_pipe(pipe);
                    }
                    if let Err(e) = self.start_remux(&mut st, "mp4") {
                        tracing::error!(error = %e, "重建 fMP4→TS 转封进程失败");
                        self.set_fatal(format!("重建 fMP4→TS 转封进程失败：{e}"));
                        return false;
                    }
                }
                st.init = Some(frag.bytes.clone());
            }
            let found = track_scales(&frag.bytes);
            if !found.is_empty() {
                st.scales = found;
            }
        } else if self.patch_tfdt && !st.scales.is_empty() {
            let offset = st.duration_ms as f64 / 1000.0;
            if let Err(e) = patch_tfdt_with_scales(&mut frag.bytes, offset, &st.scales) {
                if !st.tfdt_warned {
                    st.tfdt_warned = true;
                    tracing::warn!(error = %e, "fMP4 tfdt 补丁失败（时间轴可能不连续），继续转封");
                }
            }
        }
        let duration_ms = frag.duration_ms;
        let is_media = frag.kind == FragmentKind::Media;
        let (tx, error) = {
            let Mode::Remux(pipe) = &st.mode else {
                return false;
            };
            if is_media {
                let mut g = pipe
                    .timeline_start
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if g.is_none() {
                    *g = Some(frag.timeline_start_ms);
                }
            }
            (pipe.tx.clone(), Arc::clone(&pipe.error))
        };
        let Some(tx) = tx else {
            return false;
        };
        match tx.try_send(frag.bytes) {
            Ok(()) => {
                if is_media {
                    st.duration_ms = st.duration_ms.saturating_add(duration_ms);
                }
                true
            }
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Disconnected(_)) => {
                if let Ok(mut e) = error.lock() {
                    e.get_or_insert_with(|| "TS 转封进程已退出".to_string());
                }
                false
            }
        }
    }

    /// 带退避重试入队。
    pub fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool {
        let deadline = vigilrec_config::clock::mono() + Duration::from_millis(wait_ms);
        loop {
            // 需要保留 frag 以便 full 重试：先 clone 一份试发，成功则丢弃原件；
            // Fragment 体积就是单个分片，正常路径不产生额外拷贝。
            if self.try_send(frag.clone()) {
                return true;
            }
            if let Some(e) = self.peek_error() {
                tracing::warn!(error = %e, "TS 转封失败，放弃当前分片");
                return false;
            }
            if vigilrec_config::clock::mono() >= deadline {
                return false;
            }
            blocking_sleep(Duration::from_millis(1));
        }
    }

    fn start_remux(&self, st: &mut State, input_fmt: &str) -> std::io::Result<()> {
        let args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-fflags".into(),
            "+genpts".into(),
            "-f".into(),
            input_fmt.into(),
            "-i".into(),
            "pipe:0".into(),
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "0:a:0?".into(),
            "-c".into(),
            "copy".into(),
            "-f".into(),
            "mpegts".into(),
            "-flush_packets".into(),
            "1".into(),
            "pipe:1".into(),
        ];
        let mut child = Command::new(&self.ffmpeg)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("ffmpeg 无 stdin"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("ffmpeg 无 stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("ffmpeg 无 stderr"))?;

        let (tx, rx) = sync_channel::<Vec<u8>>(REMUX_INPUT_QUEUE_CAP);
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let stderr_text: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let inner = Arc::clone(&self.inner);
        let err_in = Arc::clone(&error);
        let err_out = Arc::clone(&error);
        let stderr_buf = Arc::clone(&stderr_text);
        let timeline_start: Arc<Mutex<Option<Option<u64>>>> = Arc::new(Mutex::new(None));
        let timeline_out = Arc::clone(&timeline_start);
        let out_seq = Arc::clone(&self.out_seq);

        let input_handle = std::thread::Builder::new()
            .name("vigilrec-ts-in".into())
            .spawn(move || {
                let mut stdin: ChildStdin = stdin;
                while let Ok(bytes) = rx.recv() {
                    if let Err(e) = stdin.write_all(&bytes) {
                        if let Ok(mut g) = err_in.lock() {
                            g.get_or_insert_with(|| format!("TS 转封 stdin 写入失败：{e}"));
                        }
                        break;
                    }
                    let _ = stdin.flush();
                }
                drop(stdin);
                if let Err(e) = child.wait() {
                    if let Ok(mut g) = err_in.lock() {
                        g.get_or_insert_with(|| format!("TS 转封进程等待失败：{e}"));
                    }
                }
            })?;
        let stderr_handle = std::thread::Builder::new()
            .name("vigilrec-ts-err".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                let mut acc = String::new();
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if acc.len() > 4096 {
                                let keep = acc.len() - 4096;
                                acc.drain(..keep);
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Ok(mut g) = stderr_buf.lock() {
                    *g = acc;
                }
            })?;
        let output_handle = std::thread::Builder::new()
            .name("vigilrec-ts-out".into())
            .spawn(move || {
                let mut pending: Vec<u8> = Vec::with_capacity(64 * 1024);
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buf[..n]);
                            // 只按 188 字节整包交付，避免 .idx 记录在半个 TS 包上。
                            let aligned = pending.len() / 188 * 188;
                            if aligned == 0 {
                                continue;
                            }
                            let chunk: Vec<u8> = pending.drain(..aligned).collect();
                            let inner = inner.lock().unwrap_or_else(|e| e.into_inner());
                            let Some(w) = inner.as_ref() else {
                                break;
                            };
                            let seq = out_seq.fetch_add(1, Ordering::Relaxed);
                            let mut frag = Fragment::media(seq, 0, chunk);
                            if seq == 0 {
                                if let Ok(g) = timeline_out.lock() {
                                    if let Some(v) = *g {
                                        frag = frag.with_timeline_start_ms(v);
                                    }
                                }
                            }
                            if !w.send_wait(frag, 5_000) {
                                if let Ok(mut g) = err_out.lock() {
                                    g.get_or_insert_with(|| "TS 输出写入队列失败".to_string());
                                }
                                break;
                            }
                        }
                        Err(e) => {
                            if let Ok(mut g) = err_out.lock() {
                                g.get_or_insert_with(|| format!("TS 转封 stdout 读取失败：{e}"));
                            }
                            break;
                        }
                    }
                }
            })?;

        st.mode = Mode::Remux(RemuxPipe {
            tx: Some(tx),
            input: Some(input_handle),
            output: Some(output_handle),
            stderr: Some(stderr_handle),
            error,
            stderr_text,
            timeline_start,
        });
        Ok(())
    }

    /// 读转封错误；`consume=false` 只窥视不取走（给 send_wait 重试循环用，
    /// 不能把错误吞掉导致上层 `take_error` 永远看不到）。
    fn remux_error(&self, consume: bool) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Mode::Remux(pipe) = &st.mode {
            let mut g = pipe.error.lock().unwrap_or_else(|e| e.into_inner());
            let msg = if consume { g.take() } else { g.clone() };
            if let Some(mut msg) = msg {
                if let Ok(stderr) = pipe.stderr_text.lock() {
                    if !stderr.trim().is_empty() {
                        msg.push('：');
                        msg.push_str(stderr.trim());
                    }
                }
                return Some(msg);
            }
        }
        None
    }

    fn peek_error(&self) -> Option<String> {
        if let Ok(g) = self.fatal.lock() {
            if let Some(msg) = g.as_ref() {
                return Some(msg.clone());
            }
        }
        self.remux_error(false)
    }

    pub fn progress(&self) -> WriterProgress {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .as_ref()
            .map_or_else(Default::default, SessionWriter::progress)
    }

    pub fn progress_handle(&self) -> Arc<ProgressCounters> {
        Arc::clone(&self.progress)
    }

    pub fn take_error(&self) -> Option<String> {
        if let Ok(mut g) = self.fatal.lock() {
            if let Some(msg) = g.take() {
                return Some(msg);
            }
        }
        if let Some(e) = self.remux_error(true) {
            return Some(e);
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.as_ref().and_then(SessionWriter::take_error)
    }

    pub fn finish(self) -> Option<WriteSummary> {
        let state = self.state.into_inner().unwrap_or_else(|e| e.into_inner());
        let inner = self.inner;
        if let Mode::Remux(pipe) = state.mode {
            join_pipe(pipe);
        }
        let writer = inner.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        writer.finish()
    }
}

fn join_pipe(mut pipe: RemuxPipe) {
    pipe.tx.take();
    if let Some(j) = pipe.input.take() {
        let _ = j.join();
    }
    if let Some(j) = pipe.output.take() {
        let _ = j.join();
    }
    if let Some(j) = pipe.stderr.take() {
        let _ = j.join();
    }
}

impl PartWriter for TsWriter {
    fn try_send(&self, frag: Fragment) -> bool {
        TsWriter::try_send(self, frag)
    }

    fn send_wait(&self, frag: Fragment, wait_ms: u64) -> bool {
        TsWriter::send_wait(self, frag, wait_ms)
    }

    fn progress(&self) -> WriterProgress {
        TsWriter::progress(self)
    }

    fn progress_handle(&self) -> Arc<ProgressCounters> {
        TsWriter::progress_handle(self)
    }

    fn take_error(&self) -> Option<String> {
        TsWriter::take_error(self)
    }

    fn finish(self: Box<Self>) -> Option<WriteSummary> {
        (*self).finish()
    }
}

fn blocking_sleep(d: Duration) {
    let multi = tokio::runtime::Handle::try_current()
        .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multi {
        tokio::task::block_in_place(|| std::thread::sleep(d));
        return;
    }
    std::thread::sleep(d);
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 回归：ffmpeg 冷启动（进程尚未开始读 stdin）时，FLV 一轮 256KB 批量解析出的
    /// 上百个 tag 不能把转封输入队列顶满导致 tag 被丢。旧容量 64 在 `sleep 1`
    /// 的假 ffmpeg 下连发 200 个 fragment 会在 50ms 等待后开始失败；512 槽应全部接纳。
    #[test]
    fn remux_input_queue_absorbs_cold_start_burst() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("slow-ffmpeg.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 1\nexec cat\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let cfg = WriterConfig::new(dir.path().join("out.ts")).without_tfdt_patch();
        let writer = TsWriter::spawn(cfg, script.to_string_lossy(), TsInputKind::Flv).unwrap();
        // 模拟冷启动 burst：200 个 4KB tag 连续入队（远大于旧容量 64）。
        for i in 0..200u64 {
            let frag = Fragment::media(i, 0, vec![i as u8; 4096]);
            assert!(
                writer.send_wait(frag, 50),
                "冷启动 burst 第 {i} 个 tag 被队列顶满（容量应足够吸收）"
            );
        }
        let _ = writer.finish();
    }
}
