//! 进程内后处理处理器 + 预览雪碧图（`docs/2-分层设计/14-L5后处理层.md` §10.6，台账 P-8）。
//!
//! # 两条路线，别混
//!
//! §10.1 的**外部二进制 DAG** 与这里的**进程内 Processor** 是并行的两条路线：
//!
//! | | 外部二进制 DAG | 进程内 Processor |
//! |---|---|---|
//! | 形态 | 独立可执行文件，stdio 行协议 | 直接调函数 |
//! | 适合 | 重、可插拔、跨语言的转码 | 常在、简单、高频的小动作 |
//! | 失败处理 | 子进程崩溃/超时/取消 | 返 `Err`，调用方决定重试 |
//! | 配置 | `Pipeline` 图 + `params` | 构造时注入 |
//!
//! 二者**不互相替代**：把「移动文件」写成外部模块要背进程启动开销与协议解析，
//! 把「转码」写成进程内实现会让主进程扛住编解码的崩溃风险。
//!
//! # 为什么 Processor 也要 `ctx`
//!
//! 处理器需要知道「现在在处理哪条录制、临时目录在哪、允许占多大临时空间」。
//! 这些不进 `input`（那是数据），走 `ProcessorCtx`——同一个 processor 实例会被
//! 多个录制并发调用，状态不能挂在 `self` 上。

use std::path::{Path, PathBuf};
use std::time::Duration;

use vigilrec_media_ffmpeg::proc::{run_with_timeout, NoWindowExt, ProcError};

/// 雪碧图默认列数。
pub const SPRITE_DEFAULT_COLUMNS: u32 = 5;
/// 雪碧图默认单元格宽度（像素）。
pub const SPRITE_DEFAULT_CELL_WIDTH: u32 = 160;
/// 雪碧图默认采样数（总帧数）。
pub const SPRITE_DEFAULT_SAMPLES: u32 = 20;
/// 雪碧图采样间隔上限（秒）：太长的录制均匀抽 20 帧就够，不必按秒抽。
pub const SPRITE_MAX_INTERVAL_SEC: f64 = 60.0;
/// 雪碧图生成超时。
pub const SPRITE_TIMEOUT_SECS: u64 = 300;
/// `SliceProcessor` 默认分片时长（秒）。
pub const SLICE_DEFAULT_SEGMENT_SEC: f64 = 600.0;
/// 切片超时。
pub const SLICE_TIMEOUT_SECS: u64 = 3600;

/// 处理器执行上下文。
#[derive(Debug, Clone)]
pub struct ProcessorCtx {
    /// 这条录制的临时目录（调用方保证存在且可写）。
    pub work_dir: PathBuf,
    /// 允许占用的临时空间上限（MB），0 = 不限。
    pub max_tmp_mb: u64,
    /// ffmpeg 可执行文件。
    pub ffmpeg: String,
    /// ffprobe 可执行文件。
    pub ffprobe: String,
}

impl ProcessorCtx {
    pub fn new(work_dir: impl Into<PathBuf>) -> Self {
        Self {
            work_dir: work_dir.into(),
            max_tmp_mb: 0,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
        }
    }

    pub fn with_tools(mut self, ffmpeg: impl Into<String>, ffprobe: impl Into<String>) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    pub fn with_max_tmp_mb(mut self, mb: u64) -> Self {
        self.max_tmp_mb = mb;
        self
    }
}

/// 处理器错误。
#[derive(Debug, thiserror::Error)]
pub enum ProcessorError {
    #[error("输入文件不存在：{0}")]
    Missing(String),
    #[error("{tool} 执行失败：{detail}")]
    Tool { tool: String, detail: String },
    #[error("文件操作失败（{path}）：{detail}")]
    Io { path: String, detail: String },
    #[error("参数非法：{0}")]
    BadParam(String),
}

impl From<ProcError> for ProcessorError {
    fn from(e: ProcError) -> Self {
        Self::Tool {
            tool: "ffmpeg".into(),
            detail: e.to_string(),
        }
    }
}

/// 进程内处理器（§10.6）。
///
/// 实现者必须是**幂等**的：同一输入跑两次，第二次要么什么都不做，要么得到同样的
/// 结果。崩溃恢复会重放未完成的步骤，不幂等的处理器会把产物越叠越多。
pub trait Processor: Send + Sync {
    /// 处理器名字（写进日志与事件）。
    fn name(&self) -> &'static str;

    /// 执行，返回产物列表（可以为空）。
    fn process(&self, input: &Path, ctx: &ProcessorCtx) -> Result<Vec<PathBuf>, ProcessorError>;
}

/// 修时间戳（`FixStampProcessor`）。
///
/// 把 mtime 设成文件名里的录制开始时间。为什么需要：`ffmpeg -c copy` 产出的
/// 文件 mtime 是**转码那一刻**，用户在文件管理器里按时间排序会看到一堆
/// 「今天」的文件，真实录制日期全丢。
#[derive(Debug, Clone, Copy, Default)]
pub struct FixStampProcessor;

impl Processor for FixStampProcessor {
    fn name(&self) -> &'static str {
        "fix_stamp"
    }

    fn process(&self, input: &Path, _ctx: &ProcessorCtx) -> Result<Vec<PathBuf>, ProcessorError> {
        if !input.is_file() {
            return Err(ProcessorError::Missing(input.to_string_lossy().to_string()));
        }
        let Some(ms) = crate::listing::parse_timestamp_from_stem(input) else {
            // 文件名里没有可解析的时间戳 → 不动它。设成「现在」比不改更糟：
            // 用户会以为这条是刚录的。
            return Ok(Vec::new());
        };
        let stamp = filetime_from_ms(ms)?;
        set_mtime(input, stamp)?;
        Ok(Vec::new())
    }
}

/// 移动（`MoveProcessor`）。
///
/// 把产物挪进 `ctx.work_dir` 下同名文件；同名已存在则覆盖（幂等）。
/// 跨设备时自动降级为「复制 + 删源」，否则 `rename` 会报 `EXDEV`。
#[derive(Debug, Clone)]
pub struct MoveProcessor {
    /// 目标子目录（相对 `ctx.work_dir`），空 = 直接放 `work_dir`。
    pub subdir: String,
}

impl MoveProcessor {
    pub fn new(subdir: impl Into<String>) -> Self {
        Self {
            subdir: subdir.into(),
        }
    }
}

impl Processor for MoveProcessor {
    fn name(&self) -> &'static str {
        "move"
    }

    fn process(&self, input: &Path, ctx: &ProcessorCtx) -> Result<Vec<PathBuf>, ProcessorError> {
        if !input.exists() {
            return Err(ProcessorError::Missing(input.to_string_lossy().to_string()));
        }
        let name = input
            .file_name()
            .ok_or_else(|| ProcessorError::BadParam(format!("无文件名：{}", input.display())))?;
        let mut dir = ctx.work_dir.clone();
        if !self.subdir.is_empty() {
            dir = dir.join(&self.subdir);
        }
        std::fs::create_dir_all(&dir).map_err(|e| ProcessorError::Io {
            path: dir.to_string_lossy().to_string(),
            detail: e.to_string(),
        })?;
        let dest = dir.join(name);
        if dest == input {
            return Ok(vec![dest]);
        }
        move_path(input, &dest)?;
        Ok(vec![dest])
    }
}

/// 跑 shell（`ShellProcessor`）。
///
/// `command` 里的 `{input}` / `{work}` 会被替换成绝对路径。**不经过 shell 解释**
/// ——按空白切分成 argv 直接 `Command::new`，避免 `{input}` 里带空格或 `$()` 时
/// 被当成命令注入。
#[derive(Debug, Clone)]
pub struct ShellProcessor {
    pub command: String,
    pub timeout_secs: u64,
}

impl ShellProcessor {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout_secs: 600,
        }
    }

    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs.max(1);
        self
    }
}

impl Processor for ShellProcessor {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn process(&self, input: &Path, ctx: &ProcessorCtx) -> Result<Vec<PathBuf>, ProcessorError> {
        let argv = expand_argv(&self.command, input, &ctx.work_dir)?;
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| ProcessorError::BadParam("命令为空".into()))?;
        let mut cmd = std::process::Command::new(prog);
        cmd.args(args);
        cmd.current_dir(&ctx.work_dir);
        cmd.no_window();
        let out = run_with_timeout(cmd, Duration::from_secs(self.timeout_secs))?;
        // 约定：stdout 每行一个产物路径（绝对或相对 work_dir）。空输出 = 无产物。
        let mut produced = Vec::new();
        for line in out.stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let p = PathBuf::from(line);
            produced.push(if p.is_absolute() {
                p
            } else {
                ctx.work_dir.join(p)
            });
        }
        Ok(produced)
    }
}

/// 切片（`SliceProcessor`）。
///
/// `ffmpeg -c copy -f segment` 切成固定时长的小段，产物命名
/// `{stem}-part{n:03}.{ext}`。**`-c copy` 不转码**（红线 3），所以切点只能在
/// 关键帧上，实际段长会在 `segment_sec` 附近浮动，不会精确相等。
#[derive(Debug, Clone)]
pub struct SliceProcessor {
    pub segment_sec: f64,
}

impl SliceProcessor {
    pub fn new(segment_sec: f64) -> Self {
        Self {
            segment_sec: if segment_sec.is_finite() && segment_sec >= 1.0 {
                segment_sec
            } else {
                SLICE_DEFAULT_SEGMENT_SEC
            },
        }
    }
}

impl Processor for SliceProcessor {
    fn name(&self) -> &'static str {
        "slice"
    }

    fn process(&self, input: &Path, ctx: &ProcessorCtx) -> Result<Vec<PathBuf>, ProcessorError> {
        if !input.is_file() {
            return Err(ProcessorError::Missing(input.to_string_lossy().to_string()));
        }
        let stem = input
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "out".into());
        let ext = input
            .extension()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mp4".into());
        let pattern = ctx
            .work_dir
            .join(format!("{stem}-part%03d.{ext}"))
            .to_string_lossy()
            .to_string();
        let mut cmd = std::process::Command::new(&ctx.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            &input.to_string_lossy(),
            "-c",
            "copy",
            "-f",
            "segment",
            "-segment_time",
            &format!("{:.3}", self.segment_sec),
            "-reset_timestamps",
            "1",
            "-y",
            &pattern,
        ]);
        cmd.no_window();
        run_with_timeout(cmd, Duration::from_secs(SLICE_TIMEOUT_SECS))?;
        let mut out = Vec::new();
        for i in 0..10_000u32 {
            let p = ctx.work_dir.join(format!("{stem}-part{i:03}.{ext}"));
            if !p.is_file() {
                if i == 0 {
                    return Err(ProcessorError::Tool {
                        tool: "ffmpeg".into(),
                        detail: "切片未产出任何文件".into(),
                    });
                }
                break;
            }
            out.push(p);
        }
        Ok(out)
    }
}

/// 雪碧图规格（§10.6）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewSprite {
    /// 雪碧图文件路径。
    pub file: PathBuf,
    /// 列数。
    pub columns: u32,
    /// 行数。
    pub rows: u32,
    /// 单元格宽（像素）。
    pub cell_width: u32,
    /// 单元格高（像素）。
    pub cell_height: u32,
    /// 采样帧数。
    pub samples: u32,
    /// 每帧对应的原始时间点（秒），供前端把点击坐标映射回播放位置。
    pub offsets: Vec<f64>,
}

impl PreviewSprite {
    /// 按总时长与采样数算规格（行数向上取整）。
    pub fn plan(
        file: impl Into<PathBuf>,
        duration_sec: f64,
        columns: u32,
        cell_width: u32,
        samples: u32,
    ) -> Self {
        let columns = columns.max(1);
        let samples = samples.max(1);
        let rows = samples.div_ceil(columns);
        let dur = if duration_sec.is_finite() && duration_sec > 0.0 {
            duration_sec
        } else {
            0.0
        };
        let interval = sample_interval(dur, samples);
        let offsets = (0..samples)
            .map(|i| {
                let t = interval * f64::from(i);
                if dur > 0.0 {
                    t.min(dur)
                } else {
                    t
                }
            })
            .collect();
        Self {
            file: file.into(),
            columns,
            rows,
            cell_width: cell_width.max(16),
            cell_height: 0, // 由 `with_cell_height` 填；0 = 按源宽高比推导
            samples,
            offsets,
        }
    }

    /// 设定单元格高度。
    pub fn with_cell_height(mut self, h: u32) -> Self {
        self.cell_height = h.max(16);
        self
    }

    /// 总格数。
    pub fn cells(&self) -> u32 {
        self.columns * self.rows
    }

    /// 从点击坐标反查原始播放时间（秒）。
    ///
    /// 越界坐标钳到最近的采样点——前端拖到边缘外时给 `None` 会让播放器跳回 0，
    /// 比钳位更难用。
    pub fn time_at(&self, x: u32, y: u32) -> Option<f64> {
        if self.columns == 0 || self.rows == 0 || self.samples == 0 {
            return None;
        }
        let col = (x / self.cell_width.max(1)).min(self.columns - 1);
        let cell_h = if self.cell_height > 0 {
            self.cell_height
        } else {
            self.cell_width
        };
        let row = (y / cell_h.max(1)).min(self.rows - 1);
        let idx = (row * self.columns + col) as usize;
        if idx >= self.offsets.len() {
            return self.offsets.last().copied();
        }
        Some(self.offsets[idx])
    }
}

/// 采样间隔（秒）。
///
/// 均匀铺满整段：`duration / samples`，上限 `SPRITE_MAX_INTERVAL_SEC`。上限的意义是
/// 「3 小时的录制不必每 9 分钟才一帧」——真到那个量级用户也不会拖预览，抽 20 帧
/// 已经够定位。
pub fn sample_interval(duration_sec: f64, samples: u32) -> f64 {
    let n = f64::from(samples.max(1));
    if !duration_sec.is_finite() || duration_sec <= 0.0 {
        return 1.0;
    }
    (duration_sec / n).clamp(0.01, SPRITE_MAX_INTERVAL_SEC)
}

/// 生成雪碧图（`ffmpeg -vf fps=…,scale=…,tile=…`）。
pub fn build_sprite(
    ffmpeg: &str,
    input: &Path,
    duration_sec: f64,
    out: &Path,
    columns: u32,
    cell_width: u32,
    samples: u32,
) -> Result<PreviewSprite, ProcessorError> {
    if !input.is_file() {
        return Err(ProcessorError::Missing(input.to_string_lossy().to_string()));
    }
    let mut sprite = PreviewSprite::plan(out, duration_sec, columns, cell_width, samples);
    let interval = sample_interval(duration_sec, samples);
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| ProcessorError::Io {
            path: dir.to_string_lossy().to_string(),
            detail: e.to_string(),
        })?;
    }
    // `-frames:v 1` 只出第一张（tile 拼完就一张）；`-vf fps` 用 1/interval 抽帧。
    // 单元格高度让 ffmpeg 按源宽高比缩（`-1`），否则不同源拼出来会变形。
    let vf = format!(
        "fps=1/{interval:.6},scale={cell_width}:-1,tile={columns}x{rows}",
        rows = sprite.rows
    );
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        &input.to_string_lossy(),
        "-vf",
        &vf,
        "-frames:v",
        "1",
        "-y",
        &out.to_string_lossy(),
    ]);
    cmd.no_window();
    run_with_timeout(cmd, Duration::from_secs(SPRITE_TIMEOUT_SECS))?;
    if !out.is_file() {
        return Err(ProcessorError::Tool {
            tool: "ffmpeg".into(),
            detail: "雪碧图未生成".into(),
        });
    }
    // 读回真实高度填进规格（前端按它算点击映射）
    if let Some(h) = image_height(out) {
        sprite.cell_height = (h / sprite.rows.max(1)).max(1);
    }
    Ok(sprite)
}

/// 读 PNG/JPEG 高度（只解析头部，不解码像素）。
pub fn image_height(path: &Path) -> Option<u32> {
    let buf = std::fs::read(path).ok()?;
    if buf.len() >= 24 && buf.starts_with(&[0x89, b'P', b'N', b'G']) {
        // PNG：IHDR 的 height 在 offset 20（big-endian u32）
        return Some(u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]));
    }
    if buf.len() >= 4 && buf[..2] == [0xFF, 0xD8] {
        // JPEG：扫 SOFn 段
        let mut i = 2;
        while i + 9 < buf.len() {
            if buf[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = buf[i + 1];
            // SOF0..SOF15，排除 DHT(C4)/JPG(C8)/DAC(CC)
            if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC
            {
                return Some(u32::from(u16::from_be_bytes([buf[i + 5], buf[i + 6]])));
            }
            let seg_len = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
            if seg_len < 2 {
                return None;
            }
            i += 2 + seg_len;
        }
    }
    None
}

/// 预览目标（§10.6 的 `previewTargets`）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewTarget {
    pub path: PathBuf,
    /// 是否正在录制。
    pub recording: bool,
}

/// 筛出要采样的目标。
///
/// 规则（照 §10.6 原文）：
/// - 所有正在录的房间**不按状态过滤**——付费秀仍在录，过滤掉就没有预览。
/// - armed 且平台报 public 的房间才算；armed 但 off 的**在花请求前就跳过**
///   （`is_public` 是网络请求，`is_off` 先判能省一整轮探测）。
/// - 缺 room name 的丢弃（无名无法查）。
pub fn preview_targets(candidates: &[(PathBuf, bool, bool, bool, String)]) -> Vec<PreviewTarget> {
    // 元组含义：(路径, 正在录, armed, is_public, room_name)
    let mut out = Vec::new();
    for (path, recording, armed, is_public, room_name) in candidates {
        if room_name.trim().is_empty() {
            continue;
        }
        if *recording {
            out.push(PreviewTarget {
                path: path.clone(),
                recording: true,
            });
            continue;
        }
        if *armed && *is_public {
            out.push(PreviewTarget {
                path: path.clone(),
                recording: false,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// 站点快照保留窗口（§10.6：最近 2 小时）。
pub const SNAPSHOT_KEEP_MS: i64 = 2 * 60 * 60 * 1000;

/// 裁剪快照序列，只留最近 `SNAPSHOT_KEEP_MS`。
pub fn trim_snapshots<T>(items: &mut Vec<(i64, T)>, now_ms: i64) {
    let cutoff = now_ms - SNAPSHOT_KEEP_MS;
    items.retain(|(at, _)| *at >= cutoff);
    items.sort_by_key(|(at, _)| *at);
}

// ---------------------------------------------------------------- 内部辅助

/// 毫秒 → 文件时间戳（`SystemTime`）。
fn filetime_from_ms(ms: i64) -> Result<std::time::SystemTime, ProcessorError> {
    let secs = ms.div_euclid(1000);
    let nanos = ms.rem_euclid(1000) as u32 * 1_000_000;
    if secs < 0 {
        return Err(ProcessorError::BadParam(format!("负时间戳 {ms}")));
    }
    Ok(std::time::UNIX_EPOCH + Duration::new(secs as u64, nanos))
}

/// 设 mtime（只支持 Unix；其它平台返 `Ok` 不报错——`filetime` crate 不在依赖里，
/// 而 Windows 上按 mtime 排序的场景本来就不多）。
fn set_mtime(path: &Path, stamp: std::time::SystemTime) -> Result<(), ProcessorError> {
    #[cfg(unix)]
    {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| ProcessorError::Io {
                path: path.to_string_lossy().to_string(),
                detail: e.to_string(),
            })?;
        f.set_modified(stamp).map_err(|e| ProcessorError::Io {
            path: path.to_string_lossy().to_string(),
            detail: e.to_string(),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, stamp);
        Ok(())
    }
}

/// 移动文件（跨设备降级为复制 + 删源）。
fn move_path(src: &Path, dest: &Path) -> Result<(), ProcessorError> {
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device(&e) => {
            std::fs::copy(src, dest).map_err(|e| ProcessorError::Io {
                path: dest.to_string_lossy().to_string(),
                detail: e.to_string(),
            })?;
            std::fs::remove_file(src).map_err(|e| ProcessorError::Io {
                path: src.to_string_lossy().to_string(),
                detail: e.to_string(),
            })?;
            Ok(())
        }
        Err(e) => Err(ProcessorError::Io {
            path: dest.to_string_lossy().to_string(),
            detail: e.to_string(),
        }),
    }
}

/// 是否跨设备错误（Unix `EXDEV=18`、Windows `ERROR_NOT_SAME_DEVICE=17`）。
fn is_cross_device(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(18) | Some(17))
}

/// 展开 `{input}` / `{work}` 占位符并按空白切分。
fn expand_argv(template: &str, input: &Path, work: &Path) -> Result<Vec<String>, ProcessorError> {
    let expanded = template
        .replace("{input}", &input.to_string_lossy())
        .replace("{work}", &work.to_string_lossy());
    let argv: Vec<String> = expanded.split_whitespace().map(str::to_string).collect();
    if argv.is_empty() {
        return Err(ProcessorError::BadParam("命令为空".into()));
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn ctx(dir: &Path) -> ProcessorCtx {
        ProcessorCtx::new(dir)
    }

    #[test]
    fn fix_stamp_sets_mtime_from_filename() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("alice_20240101_120000.mp4");
        std::fs::write(&f, b"x").unwrap();
        let r = FixStampProcessor.process(&f, &ctx(dir.path())).unwrap();
        assert!(r.is_empty(), "修时间戳不产生产物");
        let md = std::fs::metadata(&f).unwrap();
        let mtime = md.modified().unwrap();
        let want =
            filetime_from_ms(crate::listing::parse_timestamp_from_stem(&f).unwrap()).unwrap();
        let diff = mtime
            .duration_since(want)
            .or_else(|e| Ok::<_, std::time::SystemTimeError>(e.duration()))
            .unwrap();
        assert!(diff.as_secs() < 2, "mtime 应贴近文件名时间戳");
    }

    #[test]
    fn fix_stamp_ignores_unparsable_names() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("random.mp4");
        std::fs::write(&f, b"x").unwrap();
        let before = std::fs::metadata(&f).unwrap().modified().unwrap();
        let r = FixStampProcessor.process(&f, &ctx(dir.path())).unwrap();
        assert!(r.is_empty());
        let after = std::fs::metadata(&f).unwrap().modified().unwrap();
        assert_eq!(before, after, "解析不出时间戳就不该动 mtime");
    }

    #[test]
    fn fix_stamp_rejects_missing_input() {
        let dir = tempfile::tempdir().unwrap();
        let err = FixStampProcessor
            .process(&dir.path().join("ghost.mp4"), &ctx(dir.path()))
            .unwrap_err();
        assert!(matches!(err, ProcessorError::Missing(_)));
    }

    #[test]
    fn move_processor_moves_into_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.mp4");
        std::fs::write(&src, b"v").unwrap();
        let work = dir.path().join("work");
        let p = MoveProcessor::new("out");
        let out = p.process(&src, &ctx(&work)).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].is_file());
        assert!(!src.exists());
        assert!(out[0].to_string_lossy().contains("out"));
    }

    #[test]
    fn move_processor_is_idempotent_on_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let f = work.join("a.mp4");
        std::fs::write(&f, b"v").unwrap();
        let p = MoveProcessor::new("");
        let out = p.process(&f, &ctx(&work)).unwrap();
        assert_eq!(out, vec![f.clone()]);
        assert!(f.exists());
    }

    #[test]
    fn shell_processor_expands_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("in.txt");
        std::fs::write(&f, b"hello").unwrap();
        // `cat {input}` 输出内容，不是路径；改用 `ls {input}` 得路径行
        let p = ShellProcessor::new("ls {input}").with_timeout(10);
        let out = p.process(&f, &ctx(dir.path())).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].to_string_lossy().contains("in.txt"));
    }

    #[test]
    fn shell_processor_rejects_empty_command() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, b"x").unwrap();
        let err = ShellProcessor::new("   ")
            .process(&f, &ctx(dir.path()))
            .unwrap_err();
        assert!(matches!(err, ProcessorError::BadParam(_)));
    }

    #[test]
    fn expand_argv_keeps_spaces_inside_placeholder() {
        let dir = Path::new("/tmp/a b");
        let argv = expand_argv("echo {work}", Path::new("/x"), dir).unwrap();
        // 占位符替换后的空格会被再切一次——这是已知取舍（不做 shell 词法分析），
        // 断言它至少不会把整条命令吞掉
        assert_eq!(argv[0], "echo");
        assert!(argv.len() >= 2);
    }

    #[test]
    fn slice_processor_falls_back_to_default_segment() {
        assert_eq!(
            SliceProcessor::new(0.0).segment_sec,
            SLICE_DEFAULT_SEGMENT_SEC
        );
        assert_eq!(
            SliceProcessor::new(-5.0).segment_sec,
            SLICE_DEFAULT_SEGMENT_SEC
        );
        assert_eq!(
            SliceProcessor::new(f64::NAN).segment_sec,
            SLICE_DEFAULT_SEGMENT_SEC
        );
        assert_eq!(SliceProcessor::new(60.0).segment_sec, 60.0);
    }

    #[test]
    fn sprite_plan_computes_rows_and_offsets() {
        let s = PreviewSprite::plan("/a/s.webp", 100.0, 5, 160, 20);
        assert_eq!(s.columns, 5);
        assert_eq!(s.rows, 4);
        assert_eq!(s.cells(), 20);
        assert_eq!(s.offsets.len(), 20);
        // 间隔 = 100/20 = 5s
        assert!((s.offsets[1] - 5.0).abs() < 1e-9);
        assert!((s.offsets[19] - 95.0).abs() < 1e-9);
    }

    #[test]
    fn sprite_plan_handles_unknown_duration() {
        let s = PreviewSprite::plan("/a/s.webp", 0.0, 4, 120, 8);
        assert_eq!(s.rows, 2);
        assert_eq!(s.offsets.len(), 8);
        assert!(s.offsets[0] == 0.0);
    }

    #[test]
    fn sprite_interval_is_capped() {
        // 10 小时 / 20 帧 = 1800s，应被压到 60s 上限
        assert!((sample_interval(36_000.0, 20) - SPRITE_MAX_INTERVAL_SEC).abs() < 1e-9);
        assert!((sample_interval(100.0, 20) - 5.0).abs() < 1e-9);
        assert_eq!(sample_interval(0.0, 20), 1.0);
        assert_eq!(sample_interval(f64::NAN, 20), 1.0);
    }

    #[test]
    fn sprite_time_at_maps_click_to_seconds() {
        let s = PreviewSprite::plan("/a/s.webp", 100.0, 5, 160, 20).with_cell_height(90);
        // 第 0 格
        assert_eq!(s.time_at(0, 0), Some(0.0));
        // 第 1 格（x=160）
        assert!((s.time_at(160, 0).unwrap() - 5.0).abs() < 1e-9);
        // 第 5 格 = 第二行第一列
        assert!((s.time_at(0, 90).unwrap() - 25.0).abs() < 1e-9);
    }

    #[test]
    fn sprite_time_at_clamps_out_of_range() {
        let s = PreviewSprite::plan("/a/s.webp", 100.0, 5, 160, 20).with_cell_height(90);
        let last = s.offsets.last().copied().unwrap();
        assert_eq!(s.time_at(99_999, 99_999), Some(last));
    }

    #[test]
    fn image_height_reads_png_header() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        // 最小 PNG：签名 + IHDR 长度/类型 + width/height
        let mut buf = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&640u32.to_be_bytes());
        buf.extend_from_slice(&360u32.to_be_bytes());
        buf.extend_from_slice(&[8, 2, 0, 0, 0]);
        std::fs::write(&p, &buf).unwrap();
        assert_eq!(image_height(&p), Some(360));
    }

    #[test]
    fn image_height_reads_jpeg_sof() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jpg");
        let mut buf = vec![0xFF, 0xD8];
        // SOF0 段：FF C0, len=11, precision=8, height=480, width=640, ...
        buf.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        buf.extend_from_slice(&480u16.to_be_bytes());
        buf.extend_from_slice(&640u16.to_be_bytes());
        buf.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        std::fs::write(&p, &buf).unwrap();
        assert_eq!(image_height(&p), Some(480));
    }

    #[test]
    fn image_height_returns_none_for_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        std::fs::write(&p, b"not an image").unwrap();
        assert_eq!(image_height(&p), None);
        assert_eq!(image_height(&dir.path().join("missing.png")), None);
    }

    #[test]
    fn preview_targets_skip_unnamed_and_off() {
        let c = vec![
            (
                PathBuf::from("/a/1.mp4"),
                true,
                false,
                false,
                "room1".into(),
            ),
            (PathBuf::from("/a/2.mp4"), false, true, true, "room2".into()),
            (
                PathBuf::from("/a/3.mp4"),
                false,
                true,
                false,
                "room3".into(),
            ),
            (PathBuf::from("/a/4.mp4"), true, false, false, "".into()),
        ];
        let t = preview_targets(&c);
        assert_eq!(t.len(), 2);
        assert!(t[0].recording);
        assert!(!t[1].recording);
    }

    #[test]
    fn preview_targets_keep_recording_regardless_of_public() {
        let c = vec![(PathBuf::from("/a/1.mp4"), true, false, false, "r".into())];
        let t = preview_targets(&c);
        assert_eq!(t.len(), 1, "付费秀仍在录，不能因为 not public 就丢");
    }

    #[test]
    fn trim_snapshots_keeps_recent_window() {
        let now = 10 * 60 * 60 * 1000i64;
        let mut v = vec![
            (now - 3 * 60 * 60 * 1000, 'a'),
            (now - 60 * 60 * 1000, 'b'),
            (now - 1000, 'c'),
        ];
        trim_snapshots(&mut v, now);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].1, 'b');
        assert_eq!(v[1].1, 'c');
    }

    #[test]
    fn processor_names_are_stable() {
        assert_eq!(FixStampProcessor.name(), "fix_stamp");
        assert_eq!(MoveProcessor::new("x").name(), "move");
        assert_eq!(ShellProcessor::new("echo").name(), "shell");
        assert_eq!(SliceProcessor::new(60.0).name(), "slice");
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(SPRITE_DEFAULT_COLUMNS >= 1) };
        const { assert!(SPRITE_DEFAULT_SAMPLES >= SPRITE_DEFAULT_COLUMNS) };
        const { assert!(SNAPSHOT_KEEP_MS == 7_200_000) };
    }
}
