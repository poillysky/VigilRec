//! 外部进程执行底座：`CREATE_NO_WINDOW`、超时、stderr 尾部截取、ffmpeg 使用中守卫。
//!
//! 这是**媒体路径上唯一**允许拉起 ffmpeg/ffprobe 的地方（`crates/media-ffmpeg`），所有调用都经过
//! 这里，目的是把四件容易散落的事收成一处：
//!
//! 1. **Windows 不弹黑窗**：`Command::new("ffprobe")` 在 Windows 上默认弹一个控制台窗口，
//!    录制器是后台常驻进程，弹窗等于事故。必须显式 `CREATE_NO_WINDOW`。
//! 2. **超时**：`ffprobe` 读一个正在被写的、尾部半截的 mp4 时可能卡住不返回
//!    （等 `mdat` 补齐）。没有超时就会把调用方线程一起拖死。
//! 3. **stderr 只留尾部**：ffmpeg 失败时前面全是无关警告，真错误总在最后几行；
//!    整段收进日志既污染又可能几 MB。
//! 4. **使用中守卫**：二进制自更新必须在没有 ffmpeg/ffprobe 在跑时才能替换文件，
//!    否则 macOS 上替换正在执行的文件会得到 `ETXTBSY`。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// stderr 保留的尾部行数。
pub const STDERR_TAIL_LINES: usize = 12;

/// 默认外部进程超时（秒）。
pub const DEFAULT_PROC_TIMEOUT_SECS: u64 = 30;

/// 轮询子进程状态的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Windows `CREATE_NO_WINDOW`（0x08000000）。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 为 `std::process::Command` 提供 `.no_window()`（非 Windows 为空操作）。
pub trait NoWindowExt {
    /// 抑制 Windows 控制台窗口。
    fn no_window(&mut self) -> &mut Self;
}

impl NoWindowExt for Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

/// 进程内正在使用 ffmpeg/ffprobe 的计数。
static IN_USE: AtomicUsize = AtomicUsize::new(0);

/// 使用中守卫：构造 +1，`Drop` -1。
///
/// 在**每一个**拉起 ffmpeg/ffprobe 的函数作用域里持有它；自更新据此判断能否替换二进制。
#[derive(Debug)]
pub struct InUseGuard {
    _private: (),
}

impl Drop for InUseGuard {
    fn drop(&mut self) {
        IN_USE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 获取使用中守卫。
pub fn in_use() -> InUseGuard {
    IN_USE.fetch_add(1, Ordering::Relaxed);
    InUseGuard { _private: () }
}

/// 当前使用中计数。
pub fn in_use_count() -> usize {
    IN_USE.load(Ordering::Relaxed)
}

/// 当前是否没有 ffmpeg/ffprobe 在跑（自更新的必要条件之一）。
pub fn is_idle() -> bool {
    in_use_count() == 0
}

/// 外部进程执行失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcError {
    /// 可执行文件不存在或不可执行。
    NotFound(String),
    /// 拉起失败。
    Spawn(String),
    /// 超时被杀。
    Timeout {
        /// 超时秒数。
        secs: u64,
    },
    /// 非零退出。
    Exit {
        /// 退出码（被信号杀掉时为 -1）。
        code: i32,
        /// stderr 尾部。
        stderr: String,
    },
    /// 等待失败。
    Wait(String),
}

impl std::fmt::Display for ProcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(p) => write!(f, "可执行文件不存在: {p}"),
            Self::Spawn(e) => write!(f, "拉起进程失败: {e}"),
            Self::Timeout { secs } => write!(f, "外部进程超时 {secs}s"),
            Self::Exit { code, stderr } => write!(f, "外部进程退出码 {code}: {stderr}"),
            Self::Wait(e) => write!(f, "等待进程失败: {e}"),
        }
    }
}

impl std::error::Error for ProcError {}

/// 成功执行的输出。
#[derive(Debug, Clone, Default)]
pub struct ProcOutput {
    /// stdout 原文。
    pub stdout: String,
    /// stderr 尾部（最多 [`STDERR_TAIL_LINES`] 行）。
    pub stderr_tail: String,
    /// stderr 全文（质量检测等需要解析全部检测行的调用方用；日志仍只用 tail）。
    pub stderr_full: String,
}

/// 取 stderr 尾部 N 行，截断时前缀 `…`。
///
/// 单独抽成纯函数是为了可测：真错误总在尾部，但尾部判定不能依赖子进程。
pub fn stderr_tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() <= STDERR_TAIL_LINES {
        return lines.join("\n");
    }
    let tail = &lines[lines.len() - STDERR_TAIL_LINES..];
    format!("…\n{}", tail.join("\n"))
}

/// 把一个可选管道读到 EOF。
fn read_all<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut p) = pipe {
        let _ = p.read_to_end(&mut buf);
    }
    buf
}

/// 执行外部命令并等待（带超时）。
///
/// `timeout` 到点后 `kill` 子进程并返回 [`ProcError::Timeout`]——**不 kill 的话
/// 子进程会继续占着文件描述符，调用方以为结束了但磁盘还在写**。
pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<ProcOutput, ProcError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.no_window();

    let program = cmd.get_program().to_string_lossy().to_string();
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ProcError::NotFound(program)
        } else {
            ProcError::Spawn(e.to_string())
        }
    })?;

    // 读管道必须与 wait 并行：子进程把管道写满（约 64KiB）后会阻塞在 write 上
    // 永不退出，等它退出后再读就是死锁（只能拖到超时被误杀）。读线程在子进程
    // 退出/被杀、管道关闭后自然结束。
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || read_all(out_pipe));
    let err_reader = std::thread::spawn(move || read_all(err_pipe));

    let start = vigilrec_config::clock::mono();
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(ProcError::Wait(e.to_string()));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if timed_out {
        return Err(ProcError::Timeout {
            secs: timeout.as_secs(),
        });
    }

    let status = child.wait().map_err(|e| ProcError::Wait(e.to_string()))?;
    let err_text = String::from_utf8_lossy(&stderr).to_string();
    if !status.success() {
        return Err(ProcError::Exit {
            code: status.code().unwrap_or(-1),
            stderr: stderr_tail(&err_text),
        });
    }
    Ok(ProcOutput {
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr_tail: stderr_tail(&err_text),
        stderr_full: err_text,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_keeps_last_lines_only() {
        let text: String = (1..=40).map(|i| format!("line{i}\n")).collect();
        let tail = stderr_tail(&text);
        assert!(tail.starts_with('…'), "截断要有前缀标记");
        assert!(tail.contains("line40"), "尾部必须在");
        assert!(!tail.contains("line28\n"), "第 28 行应被截掉");
        assert_eq!(tail.lines().count(), STDERR_TAIL_LINES + 1, "… 也算一行");
    }

    #[test]
    fn stderr_tail_short_text_untouched() {
        assert_eq!(stderr_tail("a\nb\n"), "a\nb");
        assert_eq!(stderr_tail(""), "");
        assert_eq!(stderr_tail("\n\n  \n"), "", "空行不算内容");
    }

    #[test]
    fn guard_counts_balance() {
        // 计数是进程级的，测试并行跑时别的用例也在持守卫——只断言相对变化。
        let before = in_use_count();
        {
            let _g = in_use();
            assert!(in_use_count() > before, "持守卫期间计数必须增长");
        }
        assert_eq!(in_use_count(), before, "守卫 Drop 必须归还");
        assert_eq!(is_idle(), in_use_count() == 0, "is_idle 必须与计数严格一致");
    }

    #[test]
    fn missing_program_is_not_found() {
        let cmd = Command::new("vigilrec-definitely-not-a-real-binary");
        let err = run_with_timeout(cmd, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, ProcError::NotFound(_)), "{err}");
    }

    #[test]
    fn successful_command_captures_stdout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo hello");
        let out = run_with_timeout(cmd, Duration::from_secs(5)).unwrap();
        assert_eq!(out.stdout.trim(), "hello");
    }

    #[test]
    fn large_output_does_not_deadlock() {
        // 200KB 远超管道缓冲（~64KiB）：必须边等边读，否则子进程卡在 write 上
        // 直到超时被误杀。
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("yes a | head -c 200000");
        let out = run_with_timeout(cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(out.stdout.len(), 200_000, "大输出必须完整收回");
    }

    #[test]
    fn nonzero_exit_reports_stderr_tail() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo boom >&2; exit 3");
        let err = run_with_timeout(cmd, Duration::from_secs(5)).unwrap_err();
        match err {
            ProcError::Exit { code, stderr } => {
                assert_eq!(code, 3);
                assert!(stderr.contains("boom"), "{stderr}");
            }
            other => panic!("期望 Exit，得到 {other:?}"),
        }
    }

    #[test]
    fn timeout_kills_child() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 5");
        let start = std::time::Instant::now();
        let err = run_with_timeout(cmd, Duration::from_millis(120)).unwrap_err();
        assert!(matches!(err, ProcError::Timeout { .. }), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "必须在超时后立刻返回，实际 {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn default_timeout_is_generous_but_bounded() {
        const { assert!(DEFAULT_PROC_TIMEOUT_SECS >= 10) };
        const { assert!(DEFAULT_PROC_TIMEOUT_SECS <= 120) };
    }
}
