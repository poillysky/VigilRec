//! 模块进程拉起与流式驱动（`docs/2-分层设计/14-L5后处理层.md` §10.1，台账 P-1）。
//!
//! 职责：把一个外部模块二进制当成「流式函数」调用——stdin 喂一次
//! [`ModuleInput`]，stdout 逐行收事件，stderr 当日志，全程可取消。
//!
//! 三条设计要点：
//! 1. **双读线程 + `recv_timeout(100ms)` 轮询**：stdout 与 stderr 各一个读线程汇到
//!    同一个 channel，主循环用超时轮询，既不会因为模块长时间不吐字而漏掉取消请求，
//!    也不用为了同时读两个管道去搞 epoll/select。
//! 2. **ffmpeg 同源注入**：`PP_FFMPEG` / `PP_FFPROBE` 环境变量给显式路径，已适配的模块
//!    用它们（与主程序完全同源），未适配的走 `PATH` 兜底。杜绝模块用错版本的 ffmpeg。
//! 3. **结果码归一**：有 final_json 用它的 code；无 final_json 但进程 0 退出算 `done`；
//!    非 0 退出算 `error`；取消算 `cancelled`。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use vigilrec_state::PpExecCode;

use crate::module::{
    parse_stdout_line, ModuleInfo, ModuleInput, ModuleOutput, StdoutEvent, DESCRIBE_FLAG,
    ENV_FFMPEG, ENV_FFPROBE,
};

/// 取消检查与事件轮询的节拍。
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `--describe` 的超时（模块启动失败必须尽快暴露，不能挂在等待里）。
pub const DESCRIBE_TIMEOUT_SECS: u64 = 10;

/// stderr 尾部保留行数。
pub const STDERR_TAIL_CAP: usize = 12;

/// stderr 里这些行是 Rust panic 报告的噪声，不进日志。
const STDERR_NOISE: [&str; 2] = [
    "note: run with `RUST_BACKTRACE",
    "note: Some details are omitted",
];

/// 取消标志（`Arc<AtomicBool>`，跨线程置位）。
pub type CancelFlag = Arc<AtomicBool>;

/// 造一个未取消的标志。
pub fn make_cancel_flag() -> CancelFlag {
    Arc::new(AtomicBool::new(false))
}

/// 取消：置位。
pub fn cancel(flag: &CancelFlag) {
    flag.store(true, Ordering::SeqCst);
}

/// 是否已取消。
pub fn is_cancelled(flag: &CancelFlag) -> bool {
    flag.load(Ordering::SeqCst)
}

/// 一次节点执行的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRun {
    /// 归一后的结果码。
    pub code: PpExecCode,
    /// 展示用消息。
    pub message: Option<String>,
    /// 输出路径（`None` = 无输出）。
    pub outputs: Option<Vec<String>>,
    /// 最后一次 `STATUS:` 文本。
    pub last_status: Option<String>,
    /// 最后一次进度 `(done, total)`。
    pub last_progress: Option<(u64, u64)>,
    /// stderr 尾部（失败时用）。
    pub stderr_tail: Vec<String>,
    /// 捕获到的 panic 文本（优先于 stderr 展示）。
    pub panic_msg: Option<String>,
    /// 进程退出码（`None` = 被信号/取消杀掉）。
    pub exit_code: Option<i32>,
}

impl NodeRun {
    /// 是否成功（`ok` 或 `done`）。
    pub fn is_success(&self) -> bool {
        self.code.is_success()
    }

    /// 是否终止流水线。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.code,
            PpExecCode::Done | PpExecCode::Error | PpExecCode::Cancelled
        )
    }

    /// 有效输出路径。
    pub fn output_paths(&self) -> &[String] {
        self.outputs.as_deref().unwrap_or(&[])
    }

    /// 失败时最该展示的一句话。
    pub fn failure_reason(&self) -> String {
        if let Some(p) = &self.panic_msg {
            return p.clone();
        }
        if let Some(m) = &self.message {
            if !m.is_empty() {
                return m.clone();
            }
        }
        if let Some(last) = self.stderr_tail.last() {
            return last.clone();
        }
        match self.exit_code {
            Some(c) => format!("模块退出码 {c}"),
            None => "模块被终止".to_string(),
        }
    }
}

/// 模块进程调用的错误（拉起层面，不是模块业务失败）。
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// 可执行文件不存在或不可执行。
    #[error("模块不可执行：{path}：{detail}")]
    NotExecutable { path: String, detail: String },
    /// 拉起失败。
    #[error("拉起模块失败：{path}：{source}")]
    Spawn {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// `--describe` 超时或输出不可解析。
    #[error("模块自描述失败：{path}：{detail}")]
    Describe { path: String, detail: String },
    /// 写 stdin 失败（模块提前退出）。
    #[error("写模块输入失败：{source}")]
    Write {
        #[source]
        source: std::io::Error,
    },
}

/// 给模块进程注入 ffmpeg/ffprobe 路径与 PATH。
///
/// `PATH` 前置 `bin_dir`（ffmpeg 所在目录），保证未适配模块 `ffmpeg` 命令也能命中
/// 主程序认定的那份。
pub fn apply_tool_env(cmd: &mut Command, ffmpeg: &str, ffprobe: &str) {
    cmd.env(ENV_FFMPEG, ffmpeg);
    cmd.env(ENV_FFPROBE, ffprobe);
    let mut paths: Vec<PathBuf> = Vec::new();
    for prog in [ffmpeg, ffprobe] {
        if let Some(dir) = Path::new(prog).parent() {
            if !dir.as_os_str().is_empty() && !paths.iter().any(|p| p == dir) {
                paths.push(dir.to_path_buf());
            }
        }
    }
    if let Some(old) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&old));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}

/// 给子进程加「不弹窗」标志（Windows 上否则每个模块都会闪一个黑框）。
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 拉起 `--describe` 并按 [`ModuleInfo`] 解析（真正的实现）。
///
/// 与 [`describe`] 分开是因为 describe 的 stdout 是 `ModuleInfo`、运行期末行是
/// `ModuleOutput`，两者 schema 不同，共用一套事件解析会把它们混在一起。
pub fn describe_info(
    exe: &Path,
    ffmpeg: &str,
    ffprobe: &str,
    timeout: Duration,
) -> Result<ModuleInfo, RunError> {
    if !crate::module::is_executable_file(exe) {
        return Err(RunError::NotExecutable {
            path: exe.display().to_string(),
            detail: "不是可执行文件".to_string(),
        });
    }
    let mut cmd = Command::new(exe);
    cmd.arg(DESCRIBE_FLAG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_tool_env(&mut cmd, ffmpeg, ffprobe);
    no_window(&mut cmd);

    let child = cmd.spawn().map_err(|source| RunError::Spawn {
        path: exe.display().to_string(),
        source,
    })?;
    let mut text = Vec::new();
    let run = drive(child, timeout, &make_cancel_flag(), &mut |ev| {
        if let StdoutEvent::Log(l) = ev {
            text.push(l.clone());
        } else if let StdoutEvent::Final(f) = ev {
            // describe 的输出可能带 "code" 字段被误判成 ModuleOutput；把它序列化回去
            if let Ok(j) = serde_json::to_string(&f) {
                text.push(j);
            }
        }
    })?;

    // describe 的整段 stdout 里挑第一个能解析成 ModuleInfo 的 JSON 对象
    for line in text.iter().rev() {
        if let Ok(info) = serde_json::from_str::<ModuleInfo>(line.trim()) {
            return Ok(info.with_default_ports());
        }
    }
    Err(RunError::Describe {
        path: exe.display().to_string(),
        detail: format!(
            "未输出可解析的模块描述（退出码 {:?}，stderr: {}）",
            run.exit_code,
            run.stderr_tail.join(" | ")
        ),
    })
}

/// 拉起模块并驱动到结束。
///
/// `input` 为 `None` 时不写 stdin（describe 用）。`on_event` 逐条收 stdout 事件。
pub fn run_module(
    exe: &Path,
    input: Option<&ModuleInput>,
    ffmpeg: &str,
    ffprobe: &str,
    timeout: Duration,
    cancel: &CancelFlag,
    on_event: &mut dyn FnMut(&StdoutEvent),
) -> Result<NodeRun, RunError> {
    if !crate::module::is_executable_file(exe) {
        return Err(RunError::NotExecutable {
            path: exe.display().to_string(),
            detail: "不是可执行文件".to_string(),
        });
    }
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_tool_env(&mut cmd, ffmpeg, ffprobe);
    no_window(&mut cmd);

    let mut child = cmd.spawn().map_err(|source| RunError::Spawn {
        path: exe.display().to_string(),
        source,
    })?;

    // stdin 写完即关：模块读到 EOF 才知道输入结束
    if let Some(input) = input {
        let payload = serde_json::to_vec(input).map_err(|source| RunError::Write {
            source: std::io::Error::other(source),
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&payload)
                .and_then(|()| stdin.flush())
                .map_err(|source| RunError::Write { source })?;
            // drop(stdin) 关管道
        }
    } else {
        drop(child.stdin.take());
    }

    drive(child, timeout, cancel, on_event)
}

/// 内部事件通道。
enum ChanEvent {
    Stdout(String),
    Stderr(String),
    StdoutEof,
    StderrEof,
}

/// 主驱动循环：双读线程 + 超时轮询 + 取消。
fn drive(
    mut child: Child,
    timeout: Duration,
    cancel: &CancelFlag,
    on_event: &mut dyn FnMut(&StdoutEvent),
) -> Result<NodeRun, RunError> {
    let (tx, rx): (std::sync::mpsc::Sender<ChanEvent>, Receiver<ChanEvent>) =
        std::sync::mpsc::channel();

    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(ChanEvent::Stdout(l)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(ChanEvent::StdoutEof);
        });
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(ChanEvent::Stderr(l)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(ChanEvent::StderrEof);
        });
    }
    drop(tx);

    let mut final_out: Option<ModuleOutput> = None;
    let mut last_status: Option<String> = None;
    let mut last_progress: Option<(u64, u64)> = None;
    let mut stderr_tail: Vec<String> = Vec::new();
    let mut panic_msg: Option<String> = None;
    let mut killed = false;
    let started = vigilrec_config::clock::mono();
    let mut eofs = 0u8;

    loop {
        if is_cancelled(cancel) {
            kill_tree(&mut child);
            killed = true;
            break;
        }
        if started.elapsed() > timeout {
            kill_tree(&mut child);
            killed = true;
            break;
        }
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(ChanEvent::Stdout(line)) => {
                let Some(ev) = parse_stdout_line(&line) else {
                    continue;
                };
                match &ev {
                    StdoutEvent::Progress { done, total } => last_progress = Some((*done, *total)),
                    StdoutEvent::Status(s) => last_status = Some(s.clone()),
                    StdoutEvent::Final(f) => final_out = Some(f.clone()),
                    StdoutEvent::Log(_) => {}
                }
                on_event(&ev);
            }
            Ok(ChanEvent::Stderr(line)) => {
                if line.trim().is_empty() || STDERR_NOISE.iter().any(|n| line.contains(n)) {
                    continue;
                }
                if panic_msg.is_none() && line.contains("panicked at") {
                    panic_msg = Some(line.trim().to_string());
                }
                stderr_tail.push(line.trim().to_string());
                if stderr_tail.len() > STDERR_TAIL_CAP {
                    stderr_tail.remove(0);
                }
            }
            Ok(ChanEvent::StdoutEof) | Ok(ChanEvent::StderrEof) => {
                eofs += 1;
                if eofs >= 2 {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // 两个管道都没事件时看看进程是不是已经退了（子进程可能一个字节都没写）
                if eofs >= 2 {
                    break;
                }
                if let Ok(Some(_)) = child.try_wait() {
                    // 进程已退出，给读线程一点时间把尾巴读完
                    if eofs >= 2 {
                        break;
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let status = child.wait().ok();
    let exit_code = status.and_then(|s| s.code());

    if killed {
        return Ok(NodeRun {
            code: PpExecCode::Cancelled,
            message: Some(if is_cancelled(cancel) {
                "已取消".to_string()
            } else {
                "超时终止".to_string()
            }),
            outputs: None,
            last_status,
            last_progress,
            stderr_tail,
            panic_msg,
            exit_code,
        });
    }

    let run = match final_out {
        Some(out) => {
            let message = out
                .message
                .clone()
                .or_else(|| last_status.clone())
                .or_else(|| Some("OK".to_string()));
            NodeRun {
                code: out.code,
                message,
                outputs: out.outputs.filter(|o| !o.is_empty()),
                last_status,
                last_progress,
                stderr_tail,
                panic_msg,
                exit_code,
            }
        }
        None => {
            // 没有末行 JSON：0 退出算 done（模块没实现协议但跑通了），否则 error
            let ok = exit_code == Some(0);
            let code = if ok {
                PpExecCode::Done
            } else {
                PpExecCode::Error
            };
            let message = if ok {
                last_status.clone().or_else(|| Some("OK".to_string()))
            } else {
                Some(match exit_code {
                    Some(c) => format!("模块退出码 {c}"),
                    None => "模块被信号终止".to_string(),
                })
            };
            NodeRun {
                code,
                message,
                outputs: None,
                last_status,
                last_progress,
                stderr_tail,
                panic_msg,
                exit_code,
            }
        }
    };
    Ok(run)
}

/// 杀进程树。
///
/// Windows 必须用 `taskkill /T`：模块常拉起 ffmpeg 子进程，只 kill 模块本身会留下
/// 孤儿 ffmpeg 继续吃 CPU 和磁盘。
fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 把模块参数合并进 [`ModuleInput::params`]（`BTreeMap` 保证稳定序）。
pub fn merge_params(
    base: &BTreeMap<String, serde_json::Value>,
    overrides: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let mut out = base.clone();
    for (k, v) in overrides {
        out.insert(k.clone(), v.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::time::Instant;

    fn sh(script: &str) -> PathBuf {
        // 造一个可执行 shell 脚本当假模块
        let dir = std::env::temp_dir().join(format!(
            "vigilrec-post-runner-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mod-linux-x86_64-1.0.0");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[cfg(unix)]
    #[test]
    fn streams_progress_status_and_final() {
        let exe = sh(r#"echo "PROGRESS:1/4"
echo "STATUS:干活中"
echo '{"code":"ok","message":"完成","outputs":["/out.mp4"]}'"#);
        let mut events = Vec::new();
        let run = run_module(
            &exe,
            Some(&ModuleInput::new(vec!["/in.mp4".to_string()])),
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(20),
            &make_cancel_flag(),
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Ok);
        assert_eq!(run.outputs.as_deref(), Some(&["/out.mp4".to_string()][..]));
        assert_eq!(run.last_progress, Some((1, 4)));
        assert_eq!(run.last_status.as_deref(), Some("干活中"));
        assert!(events
            .iter()
            .any(|e| matches!(e, StdoutEvent::Progress { done: 1, total: 4 })));
    }

    #[cfg(unix)]
    #[test]
    fn stdin_carries_input_json() {
        // 模块把 stdin 原样回显成 STATUS，验证输入确实送达
        let exe = sh(r#"read -r line
echo "STATUS:$line"
echo '{"code":"done"}'"#);
        let mut input = ModuleInput::new(vec!["/a.mp4".to_string()]);
        input.recording.username = "alice".into();
        let run = run_module(
            &exe,
            Some(&input),
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(20),
            &make_cancel_flag(),
            &mut |_| {},
        )
        .unwrap();
        let status = run.last_status.unwrap();
        assert!(status.contains("\"inputs\":[\"/a.mp4\"]"));
        assert!(status.contains("alice"));
    }

    #[cfg(unix)]
    #[test]
    fn nonzero_exit_without_final_is_error() {
        let exe = sh("echo 'boom' >&2\nexit 3");
        let run = run_module(
            &exe,
            None,
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(20),
            &make_cancel_flag(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Error);
        assert_eq!(run.exit_code, Some(3));
        assert!(run.stderr_tail.iter().any(|l| l.contains("boom")));
        assert!(run.failure_reason().contains('3'));
    }

    #[cfg(unix)]
    #[test]
    fn zero_exit_without_final_is_done() {
        let exe = sh("exit 0");
        let run = run_module(
            &exe,
            None,
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(20),
            &make_cancel_flag(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Done);
        assert!(run.outputs.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_kills_and_reports_cancelled() {
        let exe = sh("sleep 30");
        let flag = make_cancel_flag();
        let f = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel(&f);
        });
        let start = Instant::now();
        let run = run_module(
            &exe,
            None,
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(60),
            &flag,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Cancelled);
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "取消必须立刻生效，实际耗时 {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_module() {
        let exe = sh("sleep 30");
        let start = Instant::now();
        let run = run_module(
            &exe,
            None,
            "ffmpeg",
            "ffprobe",
            Duration::from_millis(300),
            &make_cancel_flag(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Cancelled);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn panic_line_is_captured() {
        let exe = sh(r#"echo "thread 'main' panicked at src/x.rs:1:1:" >&2
echo "note: run with \`RUST_BACKTRACE=1\`" >&2
exit 101"#);
        let run = run_module(
            &exe,
            None,
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(20),
            &make_cancel_flag(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(run.code, PpExecCode::Error);
        assert!(run.panic_msg.is_some());
        assert!(run.failure_reason().contains("panicked"));
        // 噪声行被过滤
        assert!(!run.stderr_tail.iter().any(|l| l.contains("RUST_BACKTRACE")));
    }

    #[cfg(unix)]
    #[test]
    fn describe_reads_module_info() {
        let exe = sh(
            r#"echo '{"id":"cover","name":"封面","version":"1.0.0","input_types":["VideoFile"],"output_types":["ImageFile"]}'"#,
        );
        let info = describe_info(&exe, "ffmpeg", "ffprobe", Duration::from_secs(20)).unwrap();
        assert_eq!(info.id, "cover");
        assert_eq!(info.input_type(0), crate::module::PortType::VideoFile);
        assert_eq!(info.output_type(0), crate::module::PortType::ImageFile);
    }

    #[cfg(unix)]
    #[test]
    fn describe_defaults_missing_ports() {
        let exe = sh(r#"echo '{"id":"plain"}'"#);
        let info = describe_info(&exe, "ffmpeg", "ffprobe", Duration::from_secs(20)).unwrap();
        assert_eq!(info.input_types, vec![crate::module::PortType::AnyFile]);
        assert_eq!(info.output_types, vec![crate::module::PortType::AnyFile]);
    }

    #[cfg(unix)]
    #[test]
    fn describe_without_json_is_error() {
        let exe = sh("echo hello");
        let err = describe_info(&exe, "ffmpeg", "ffprobe", Duration::from_secs(20)).unwrap_err();
        assert!(matches!(err, RunError::Describe { .. }));
    }

    #[test]
    fn missing_binary_is_not_executable() {
        let err = describe_info(
            Path::new("/definitely/not/here/mod-linux-x86_64-1.0.0"),
            "ffmpeg",
            "ffprobe",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(err, RunError::NotExecutable { .. }));
    }

    #[test]
    fn tool_env_is_injected() {
        let mut cmd = Command::new("true");
        apply_tool_env(&mut cmd, "/opt/ff/bin/ffmpeg", "/opt/ff/bin/ffprobe");
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string())
                        .unwrap_or_default(),
                )
            })
            .collect();
        assert!(envs
            .iter()
            .any(|(k, v)| k == ENV_FFMPEG && v == "/opt/ff/bin/ffmpeg"));
        assert!(envs
            .iter()
            .any(|(k, v)| k == ENV_FFPROBE && v == "/opt/ff/bin/ffprobe"));
        let path = envs.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v);
        assert!(
            path.unwrap().starts_with("/opt/ff/bin"),
            "PATH 必须前置 ffmpeg 目录，否则未适配模块会用到系统里另一份 ffmpeg"
        );
    }

    #[test]
    fn node_run_predicates() {
        let mk = |code| NodeRun {
            code,
            message: None,
            outputs: None,
            last_status: None,
            last_progress: None,
            stderr_tail: Vec::new(),
            panic_msg: None,
            exit_code: Some(0),
        };
        assert!(mk(PpExecCode::Ok).is_success());
        assert!(mk(PpExecCode::Done).is_success());
        assert!(!mk(PpExecCode::Skipped).is_success());
        assert!(!mk(PpExecCode::Ok).is_terminal());
        assert!(mk(PpExecCode::Done).is_terminal());
        assert!(mk(PpExecCode::Error).is_terminal());
        assert!(mk(PpExecCode::Cancelled).is_terminal());
    }

    #[test]
    fn merge_params_overrides() {
        let mut base = BTreeMap::new();
        base.insert("a".to_string(), serde_json::json!(1));
        base.insert("b".to_string(), serde_json::json!(2));
        let mut over = BTreeMap::new();
        over.insert("b".to_string(), serde_json::json!(9));
        over.insert("c".to_string(), serde_json::json!(3));
        let merged = merge_params(&base, &over);
        assert_eq!(merged.get("a"), Some(&serde_json::json!(1)));
        assert_eq!(merged.get("b"), Some(&serde_json::json!(9)));
        assert_eq!(merged.get("c"), Some(&serde_json::json!(3)));
    }
}
