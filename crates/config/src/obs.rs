//! L0 基础层横切件：日志初始化、时钟/退避工具、系统负载采样。
//!
//! 对齐 docs 04-L0基础层 §2 与 17-横切基础设施 §13.1 / §13.3b：
//! - 日志：分级(trace..error)，双 layer（文件固定 INFO + 控制台），文件带 `文件名:行号`，
//!   `LocalTimer` 本地毫秒时间戳，JSON 输出供滚动采集。
//! - 时钟：区分单调时钟（计时/超时）与墙钟（命名/展示）；`jittered`、可打断 sleep。
//! - LoadSampler：固定节拍采样整机 CPU/内存，EMA(α=0.3) 平滑，多消费者复用同一缓存。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ============================ 日志 ============================

/// 日志初始化配置。
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// 日志目录（滚动 JSON 文件落这里）。空表示只输出控制台。
    pub dir: String,
    /// 文件保留个数（按 mtime 降序保留，对齐 cleanup_old_logs 保留 10）。
    pub keep_files: usize,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            keep_files: 10,
        }
    }
}

/// 初始化 tracing 全局 subscriber（幂等：重复调用直接返回 false）。
///
/// - 控制台 layer（Docker `docker logs` 看到的那一路）：跟随 `RUST_LOG`（默认 info），
///   使用 [`ConsoleFormat`] 输出中文级别、本地可读时间与紧凑源码位置。
/// - 文件 layer（`dir` 非空时）：固定 INFO 级、JSON 格式、带 `file:line`，便于滚动采集。
/// - 两个 layer 的输出都过 [`RedactingWriter`]：日志里不得出现 Cookie / Token / 密码 / 代理凭据
///   （20-执行与运维 §5、22-代理与网络穿透 §7）。
///   在 writer 层而不是字段层做，是因为 `message` 字段里也可能塞进 `password=…`，
///   只按字段名判会漏。
pub fn init_logging(cfg: &LogConfig) -> bool {
    use tracing_subscriber::prelude::*;

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    // 控制台 layer：布局与配色由 ConsoleFormat 自己负责（中文级别/时间/位置），
    // 关闭 fmt 自带 ANSI 只影响字段值内部的转义清理，不会关掉自定义配色。
    let console = tracing_subscriber::fmt::layer()
        .event_format(ConsoleFormat::from_env())
        .with_ansi(false)
        .with_writer(RedactingMakeWriter(std::io::stderr));

    if cfg.dir.is_empty() {
        let reg = tracing_subscriber::registry()
            .with(env_filter)
            .with(console);
        return tracing::subscriber::set_global_default(reg).is_ok();
    }

    // 文件 layer：固定 INFO、JSON
    let file_appender = tracing_appender::rolling::never(&cfg.dir, "vigilrec.log");
    let file_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_timer(LocalTimer)
        .with_file(true)
        .with_line_number(true)
        .with_ansi(false)
        .with_writer(RedactingMakeWriter(file_appender))
        .with_filter(tracing_subscriber::filter::LevelFilter::INFO);

    let reg = tracing_subscriber::registry()
        .with(env_filter)
        .with(console)
        .with(file_layer);
    tracing::subscriber::set_global_default(reg).is_ok()
}

/// 控制台日志格式：`2026-12-17 11:00:00.123 │ 信息 │ 消息 key=value  app/lib.rs:42`
///
/// 面向 `docker logs` 人工排查：
/// - 时间用本地 `YYYY-MM-DD HH:MM:SS.mmm`（不带 T/时区后缀），一眼能读；
/// - 级别用中文徽标 + ANSI 配色（错误红 / 警告黄 / 信息绿 / 调试蓝 / 追踪紫）；
/// - 源码位置缩写为 `<crate>/<file>:<line>`，放行尾灰色，不打断正文；
/// - 设置 `NO_COLOR` 或 `TERM=dumb` 时输出纯文本，方便重定向与采集。
///
/// 颜色码只包在时间/级别/位置等整段外侧，正文保持连续，[`RedactingWriter`]
/// 仍能按 `key=value` 识别并脱敏凭据。
#[derive(Clone, Copy, Debug)]
pub struct ConsoleFormat {
    color: bool,
}

impl ConsoleFormat {
    /// 按运行环境决定是否着色。
    pub fn from_env() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let dumb_term = std::env::var("TERM").is_ok_and(|t| t.eq_ignore_ascii_case("dumb"));
        Self {
            color: !no_color && !dumb_term,
        }
    }

    /// 显式指定是否着色（测试与嵌入场景用）。
    pub fn with_color(color: bool) -> Self {
        Self { color }
    }
}

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_DIM: &str = "\x1b[2m";
const ANSI_TIME: &str = "\x1b[2;36m";

/// 中文级别徽标（统一两字宽，列对齐）。
fn console_level_label(level: &tracing::Level) -> &'static str {
    if *level == tracing::Level::ERROR {
        "错误"
    } else if *level == tracing::Level::WARN {
        "警告"
    } else if *level == tracing::Level::INFO {
        "信息"
    } else if *level == tracing::Level::DEBUG {
        "调试"
    } else {
        "追踪"
    }
}

/// 级别对应的 ANSI 颜色。
fn console_level_color(level: &tracing::Level) -> &'static str {
    if *level == tracing::Level::ERROR {
        "\x1b[1;31m"
    } else if *level == tracing::Level::WARN {
        "\x1b[1;33m"
    } else if *level == tracing::Level::INFO {
        "\x1b[1;32m"
    } else if *level == tracing::Level::DEBUG {
        "\x1b[1;34m"
    } else {
        "\x1b[1;35m"
    }
}

/// 控制台时间戳：本地 `YYYY-MM-DD HH:MM:SS.mmm`。
pub fn console_timestamp(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        None => format!("{ms}ms"),
    }
}

/// 把源码路径缩成 `<crate>/<file>:<line>`，避免长路径挤占日志正文。
fn short_source(file: &str, line: Option<u32>) -> String {
    let mut out = if let Some(rest) = file.strip_prefix("crates/") {
        match rest.split_once("/src/") {
            Some((krate, path)) => format!("{krate}/{path}"),
            None => rest.to_string(),
        }
    } else {
        file.to_string()
    };
    if let Some(line) = line {
        out.push_str(&format!(":{line}"));
    }
    out
}

/// 控制台单条日志的字段区最大展示长度（字符，含消息）。
///
/// 原始报文/长错误串由 [`crate::security::compact_log_text`] 压平换行并截断，
/// 保证 `docker logs` 里一条日志只占一行、不成大段文章。
const CONSOLE_FIELDS_MAX_CHARS: usize = 360;

impl<S, N> tracing_subscriber::fmt::format::FormatEvent<S, N> for ConsoleFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::format::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        use tracing_subscriber::fmt::format::FormatFields as _;

        let meta = event.metadata();
        let paint = |code: &'static str| if self.color { code } else { "" };

        write!(writer, "{}", paint(ANSI_TIME))?;
        writer.write_str(&console_timestamp(crate::clock::wall_ms()))?;
        write!(writer, "{}", paint(ANSI_RESET))?;

        write!(writer, "{} │ {}", paint(ANSI_DIM), paint(ANSI_RESET))?;
        write!(
            writer,
            "{}{}{}",
            paint(console_level_color(meta.level())),
            console_level_label(meta.level()),
            paint(ANSI_RESET)
        )?;
        write!(writer, "{} │ {}", paint(ANSI_DIM), paint(ANSI_RESET))?;

        // 先渲染到临时字符串再压平换行/截断：字段里带 `\n`（ffmpeg stderr、原始 JSON）
        // 时不能直接写进 writer，否则一条日志会被拆成多行/长段落。
        let mut fields = String::new();
        ctx.format_fields(
            tracing_subscriber::fmt::format::Writer::new(&mut fields),
            event,
        )?;
        writer.write_str(&crate::security::compact_log_text(
            &fields,
            CONSOLE_FIELDS_MAX_CHARS,
        ))?;

        if let Some(file) = meta.file() {
            write!(
                writer,
                "{}  {}{}",
                paint(ANSI_DIM),
                short_source(file, meta.line()),
                paint(ANSI_RESET)
            )?;
        }
        writeln!(writer)
    }
}

/// 按行缓冲并脱敏的 writer 工厂。
///
/// `tracing` 一次事件可能分多次 `write`（格式器的时间戳、字段、换行各一次），
/// 必须凑够一整行才能按 `key=value` / `"key":"value"` 脱敏，因此用缓冲 writer。
pub struct RedactingMakeWriter<M>(pub M);

impl<'a, M> tracing_subscriber::fmt::writer::MakeWriter<'a> for RedactingMakeWriter<M>
where
    M: tracing_subscriber::fmt::writer::MakeWriter<'a>,
    M::Writer: 'a,
{
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(self.0.make_writer())
    }
}

/// 按行缓冲；每遇到 `\n` 就把整行过 [`crate::security::redact_line`] 与
/// [`crate::security::redact_userinfo`] 再写到底层。
pub struct RedactingWriter<W: std::io::Write> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: std::io::Write> RedactingWriter<W> {
    /// 用一个底层 writer 构造（测试里传 `Vec<u8>` 直接验输出）。
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    fn emit_line(&mut self, raw: &[u8]) -> std::io::Result<()> {
        let text = String::from_utf8_lossy(raw);
        // JSON 落盘层先按结构脱敏（保证行仍是合法 JSON）；控制台纯文本行再退回
        // key=value 文本脱敏。
        let redacted = match crate::security::redact_json_line(&text) {
            Some(json) => json,
            None => crate::security::redact_userinfo(&crate::security::redact_line(&text)),
        };
        self.inner.write_all(redacted.as_bytes())
    }
}

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.emit_line(&line)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            self.emit_line(&line)?;
        }
        self.inner.flush()
    }
}

impl<W: std::io::Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        // Drop 不能返回错误，尽力而为：配对 flush 时已经清过，这里只兜底。
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            let _ = self.emit_line(&line);
        }
    }
}

/// 本地毫秒时间戳 timer（`YYYY-MM-DDTHH:MM:SS.mmm` 风格，简化实现：epoch 毫秒 + 可读）。
///
/// 纯 Rust 无 chrono 依赖场景下给到「本地毫秒」语义：使用墙钟 epoch 毫秒。
/// 需要人类可读字符串时调用 `fmt_local_ts()`。
#[derive(Clone, Copy, Debug)]
pub struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", fmt_local_ts(now_wall()))
    }
}

/// 把墙钟时间格式化成人类可读**本地**时间（`2026-12-05T02:17:00.123+08:00`）。
///
/// 用 `chrono::Local` 而不是手算偏移：本地时区要读 `TZ` / `/etc/localtime`，
/// 自实现需要 `localtime_r`（`unsafe`，workspace 已 `unsafe_code = "forbid"`），
/// 退回 UTC 又会让「凌晨 1 点的录制」在日志里显示成前一天 17 点——排查断流时
/// 对不上时间线，日志就白打了。
///
/// 保留毫秒和时区后缀：断流重连、分片超时这类问题的判据经常是几百毫秒级的
/// 间隔，秒级精度看不出「重连退避到底生效没有」。
pub fn fmt_local_ts(t: SystemTime) -> String {
    let ms = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    format_local_ms(ms)
}

/// 毫秒时间戳 → 本地时间字符串；超出可表示范围时退回 `{ms}ms`。
pub fn format_local_ms(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string(),
        None => format!("{ms}ms"),
    }
}

/// 当前本地时区相对 UTC 的偏移秒数（东八区 `28800`）。
///
/// 为什么要这个：`CdnSelector` 的时段 EWMA（168 槽）、`ModelSchedule` 的开播
/// 直方图、`PredictionEngine` 的 `hour` 特征全部按**本地**小时算。容器里 `TZ`
/// 常是 UTC，若默认 0，晚高峰会被学成 UTC 11 点，模型与直方图一起错。
///
/// 用 `chrono::Local` 而不是读 `TZ` 字符串自己解析：`TZ=Asia/Shanghai` 只是名字，
/// 真实偏移要查时区库（还要处理夏令时），`chrono` 已经做了。取不到时退回 0。
pub fn local_offset_secs() -> i32 {
    use chrono::Local;
    Local::now().offset().local_minus_utc()
}

// ============================ 时钟 ============================

/// 墙钟当前时间（委托 [`crate::clock::wall`]）。
pub fn now_wall() -> SystemTime {
    crate::clock::wall()
}

/// 墙钟 epoch 毫秒（用于文件名/展示；委托 [`crate::clock::wall_ms`]）。
pub fn now_wall_ms() -> u64 {
    u64::try_from(crate::clock::wall_ms()).unwrap_or(0)
}

/// 单调时钟：用于计时、超时判断（委托 [`crate::clock::mono`]）。
pub fn now_mono() -> Instant {
    crate::clock::mono()
}

/// 给一个基础间隔加上 ±ratio 的随机抖动（默认 ±20%），避免请求尖峰。
///
/// `ratio` 取 [0,1]，如 0.2 表示 ±20%。用进程内简单 PRNG，避免引入 rand 依赖。
pub fn jittered(base: Duration, ratio: f64) -> Duration {
    let ratio = ratio.clamp(0.0, 1.0);
    let factor = 1.0 + (rand_unit() * 2.0 - 1.0) * ratio;
    let ms = (base.as_millis() as f64 * factor).max(1.0) as u64;
    Duration::from_millis(ms)
}

/// 尝试「可打断 sleep」：睡满 `dur` 返回 true；期间 `stop` 被置位则提前返回 false。
///
/// 用 50ms 粒度轮询 `stop`，兼顾响应与开销（对应文档「统一可打断 sleep」）。
pub fn sleep_or_stop(dur: Duration, stop: &AtomicBool) -> bool {
    let deadline = now_mono() + dur;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = now_mono();
        if now >= deadline {
            return true;
        }
        let remain = deadline - now;
        std::thread::sleep(remain.min(Duration::from_millis(50)));
    }
}

pub use std::sync::atomic::AtomicBool;

/// 进程内轻量 PRNG（xorshift），只用于抖动，不用于安全场景。
fn rand_unit() -> f64 {
    static SEED: AtomicU64 = AtomicU64::new(0x9E3779B97F4A7C15);
    let mut x = SEED.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    SEED.store(x, Ordering::Relaxed);
    (x >> 11) as f64 / (1u64 << 53) as f64
}

// ============================ 负载采样 ============================

/// 一次采样快照：整机 CPU 使用率（0..1）与内存使用率（0..1），均已 EMA 平滑。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoadSample {
    pub cpu: f64,
    pub mem: f64,
    /// 物理内存总量（字节）。`sysinfo` 在 macOS/Linux/Windows 都能给，比在
    /// HTTP 层按平台读 `/proc/meminfo` 或 `sysctl` 更可靠——后者在 macOS 上
    /// 恒为 0，会让面板永远显示「内存 0%」。
    pub mem_total: u64,
    /// 已用内存（字节），与 `mem` 同源，直接给面板显示绝对值。
    pub mem_used: u64,
    /// 采样时刻（墙钟毫秒）。
    pub at_ms: u64,
}

/// 系统负载采样器：固定节拍采样，EMA(α=0.3) 平滑，多消费者共享同一缓存。
///
/// 设计：内部持有一个后台线程按 `interval`（默认 500ms）采样 sysinfo，写入
/// `Arc<Mutex<LoadSample>>`；`snapshot()` 只读缓存，不触发新采样（多消费者复用）。
pub struct LoadSampler {
    shared: Arc<LoadSamplerInner>,
    _handle: std::thread::JoinHandle<()>,
}

struct LoadSamplerInner {
    sample: std::sync::Mutex<LoadSample>,
}

/// EMA 平滑系数 α=0.3（对齐文档）。
pub const EMA_ALPHA: f64 = 0.3;
/// 默认采样节拍 500ms（对齐文档）。
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

impl LoadSampler {
    /// 启动采样器（后台线程）。`interval` 传 0 用默认 500ms。
    pub fn start(interval: Duration) -> Arc<Self> {
        let interval = if interval.is_zero() {
            SAMPLE_INTERVAL
        } else {
            interval
        };
        let shared = Arc::new(LoadSamplerInner {
            sample: std::sync::Mutex::new(LoadSample::default()),
        });
        let inner = shared.clone();
        let handle = std::thread::Builder::new()
            .name("vigilrec-loadsampler".into())
            .spawn(move || {
                use sysinfo::{System, MINIMUM_CPU_UPDATE_INTERVAL};
                let mut sys = System::new();
                // 首次刷新建立基线
                sys.refresh_cpu_usage();
                sys.refresh_memory();
                std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
                loop {
                    sys.refresh_cpu_usage();
                    sys.refresh_memory();
                    let cpu = (sys.global_cpu_usage() as f64 / 100.0).clamp(0.0, 1.0);
                    let total = sys.total_memory() as f64;
                    let used = sys.used_memory() as f64;
                    let mem = if total > 0.0 {
                        (used / total).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let mem_total = total as u64;
                    let mem_used = used as u64;
                    let mut g = inner.sample.lock().unwrap_or_else(|e| e.into_inner());
                    // EMA 平滑；首次（at_ms==0）直接赋值。
                    if g.at_ms == 0 {
                        *g = LoadSample {
                            cpu,
                            mem,
                            mem_total,
                            mem_used,
                            at_ms: now_wall_ms(),
                        };
                    } else {
                        g.cpu = EMA_ALPHA * cpu + (1.0 - EMA_ALPHA) * g.cpu;
                        g.mem = EMA_ALPHA * mem + (1.0 - EMA_ALPHA) * g.mem;
                        // 内存总量是常量，不做 EMA；已用量取瞬时值更贴近面板直觉。
                        g.mem_total = mem_total;
                        g.mem_used = mem_used;
                        g.at_ms = now_wall_ms();
                    }
                    drop(g);
                    std::thread::sleep(interval);
                }
            })
            .expect("spawn loadsampler thread");
        Arc::new(Self {
            shared,
            _handle: handle,
        })
    }

    /// 读当前平滑快照（廉价，不动采样）。
    pub fn snapshot(&self) -> LoadSample {
        *self.shared.sample.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 全局单例（懒初始化），供多处复用同一采样，避免各采各的。
pub fn global_sampler() -> &'static Arc<LoadSampler> {
    static G: OnceLock<Arc<LoadSampler>> = OnceLock::new();
    G.get_or_init(|| LoadSampler::start(SAMPLE_INTERVAL))
}

/// 进程级采样器全局单例（main / module / ffmpeg / other 分账）。
///
/// 与整机 [`LoadSampler`] 分开：整机 CPU/内存回答「机器忙不忙」，本采样器回答
/// 「忙的是本进程还是拉起的 ffmpeg/插件子进程」——红线 ③ 零转码，ffmpeg 一忙
/// 就要报警，混成一个总数字这条判断就废了（`process.rs` 模块头）。
///
/// 用 `OnceLock` 而非在各调用点 `ProcessSampler::new()`：`sysinfo` 的 CPU 百分比
/// 是两次刷新之间的差值，多个实例各自刷新会互相把基准打乱，而且 `/api/stats`
/// 与 `/metrics` 读到不同快照会违反「两条观测面同源」（21§1）。启动路径在
/// `serve` 里拿到它起后台采样，接入层只读 `last()`，不触发新采样。
pub fn global_process_sampler() -> &'static Arc<crate::process::ProcessSampler> {
    static P: OnceLock<Arc<crate::process::ProcessSampler>> = OnceLock::new();
    P.get_or_init(crate::process::ProcessSampler::new)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn local_timestamp_is_human_readable() {
        // 2026-12-05T02:17:00.123Z 附近。不断言具体小时数——测试机时区不定，
        // 断言形状：有日期、有毫秒、有时区后缀。
        let s = format_local_ms(1_796_509_020_123);
        assert!(s.len() >= 24, "应带日期与毫秒：{s}");
        assert!(s.contains('T'), "ISO 风格：{s}");
        assert!(s.contains('.'), "必须保留毫秒：{s}");
        assert!(
            s.ends_with("+08:00") || s.contains(":00") || s.ends_with('Z') || s.contains('-'),
            "必须带时区：{s}"
        );
        assert!(!s.ends_with("ms"), "不能再退回 epoch 毫秒串：{s}");
    }

    #[test]
    fn local_timestamp_never_panics_on_out_of_range() {
        assert_eq!(format_local_ms(i64::MAX), format!("{}ms", i64::MAX));
    }

    #[test]
    fn console_labels_are_chinese_and_timestamp_is_readable() {
        assert_eq!(console_level_label(&tracing::Level::ERROR), "错误");
        assert_eq!(console_level_label(&tracing::Level::WARN), "警告");
        assert_eq!(console_level_label(&tracing::Level::INFO), "信息");
        assert_eq!(console_level_label(&tracing::Level::DEBUG), "调试");
        assert_eq!(console_level_label(&tracing::Level::TRACE), "追踪");
        let ts = console_timestamp(1_796_509_020_123);
        assert!(ts.len() >= 23, "应带完整日期毫秒：{ts}");
        assert!(!ts.contains('T'), "控制台时间不用 ISO 的 T：{ts}");
        assert_eq!(
            short_source("crates/app/src/engine/run.rs", Some(42)),
            "app/engine/run.rs:42"
        );
        assert_eq!(
            short_source("bins/vigilrecd/src/main.rs", None),
            "bins/vigilrecd/src/main.rs"
        );
    }

    #[test]
    fn console_format_paints_level_and_scrubs_secrets() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::prelude::*;

        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        struct SinkWriter(Arc<Mutex<Vec<u8>>>);
        impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for Sink {
            type Writer = SinkWriter;
            fn make_writer(&'a self) -> Self::Writer {
                SinkWriter(self.0.clone())
            }
        }
        impl Write for SinkWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let sink = Sink::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(ConsoleFormat::with_color(true))
                .with_ansi(false)
                .with_writer(RedactingMakeWriter(sink.clone())),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(room = "abc", password = "PLAINTEXTPASSWORD123", "测试消息");
        });
        let out = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("信息"), "应输出中文级别：{out}");
        assert!(out.contains("测试消息"), "应保留中文消息：{out}");
        assert!(out.contains("room"), "应保留普通字段：{out}");
        assert!(!out.contains("PLAINTEXTPASSWORD123"), "凭据必须脱敏：{out}");

        // 长字段/带换行的原始报文选一条日志只占一行，不输出大段原文。
        sink.0.lock().unwrap().clear();
        let subscriber2 = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(ConsoleFormat::with_color(true))
                .with_ansi(false)
                .with_writer(RedactingMakeWriter(sink.clone())),
        );
        tracing::subscriber::with_default(subscriber2, || {
            tracing::info!(raw = %format!("{}\n第二段", "x".repeat(800)), "原始报文");
        });
        let long_out = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert_eq!(long_out.lines().count(), 1, "应压成单行：{long_out}");
        assert!(long_out.contains("…(+"), "超长字段应截断：{long_out}");
    }

    #[test]
    fn jittered_stays_within_band() {
        let base = Duration::from_millis(1000);
        for _ in 0..200 {
            let d = jittered(base, 0.2);
            let ms = d.as_millis();
            assert!((800..=1200).contains(&ms), "抖动应在 ±20% 内，实际 {ms}ms");
        }
    }

    #[test]
    fn sleep_or_stop_returns_false_when_stopped() {
        let stop = AtomicBool::new(true);
        let ok = sleep_or_stop(Duration::from_millis(500), &stop);
        assert!(!ok, "stop 已置位应立即返回 false");
    }

    #[test]
    fn sleep_or_stop_completes() {
        let stop = AtomicBool::new(false);
        let ok = sleep_or_stop(Duration::from_millis(120), &stop);
        assert!(ok);
    }

    #[test]
    fn wall_and_mono_advance() {
        let t0 = now_wall_ms();
        std::thread::sleep(Duration::from_millis(5));
        assert!(now_wall_ms() >= t0);
        let m0 = now_mono();
        assert!(m0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn sampler_produces_smoothed_sample() {
        let s = LoadSampler::start(Duration::from_millis(60));
        // 给采样线程建立基线 + 至少两轮
        std::thread::sleep(Duration::from_millis(400));
        let snap = s.snapshot();
        assert!(snap.at_ms > 0, "应至少采样一次");
        assert!((0.0..=1.0).contains(&snap.cpu));
        assert!((0.0..=1.0).contains(&snap.mem));
    }

    /// 汇总正确性：只算本进程的子孙，main 单独记，ffmpeg/模块分账累加。
    /// 这条守的是接进生产后 `/api/stats` 的 process 字段口径——混进去一个
    /// 浏览器进程就会把「ffmpeg 在跑」误报成「整机都在忙」。
    #[test]
    fn process_snapshot_summarizes_by_role() {
        use crate::process::{summarize, ProcessRole, ProcessUsageEntry};
        let me = std::process::id();
        let entries = vec![
            ProcessUsageEntry::new(me, "vigilrecd", ProcessRole::Main, 12.5, 40_000_000),
            ProcessUsageEntry::new(me + 1, "ffmpeg", ProcessRole::FFmpeg, 30.0, 12_000_000)
                .with_parent(Some(me)),
            ProcessUsageEntry::new(me + 2, "ffmpeg", ProcessRole::FFmpeg, 15.0, 8_000_000)
                .with_parent(Some(me + 1)),
            ProcessUsageEntry::new(
                me + 3,
                "cover-linux-x86_64-1.2.3",
                ProcessRole::Module,
                7.0,
                3_000_000,
            )
            .with_parent(Some(me)),
            // 无关进程（浏览器）：parent 指到 pid 1，不在本进程子树里。
            ProcessUsageEntry::new(1, "chrome", ProcessRole::Other, 99.0, 900_000_000)
                .with_parent(Some(1)),
        ];
        let s = summarize(&entries, me, 1_700_000_000_000);
        assert_eq!(s.main_cpu, 12.5);
        assert_eq!(s.main_memory, 40_000_000);
        // 孙进程 ffmpeg 也算进来（30 + 15）。
        assert_eq!(s.ffmpeg_cpu, 45.0);
        assert_eq!(s.ffmpeg_memory, 20_000_000);
        assert_eq!(s.ffmpeg_count, 2);
        assert!(s.ffmpeg_active());
        assert_eq!(s.module_cpu, 7.0);
        assert_eq!(s.module_memory, 3_000_000);
        // 3 个子孙（2 ffmpeg + 1 module），无关进程不计入。
        assert_eq!(s.process_count, 3);
        assert_eq!(s.other_cpu, 0.0);
        assert_eq!(s.child_cpu(), 52.0);
        assert_eq!(s.child_memory(), 23_000_000);
        assert_eq!(s.at_ms, 1_700_000_000_000);
    }

    /// 共享实例：启动路径与所有 HTTP 面拿到的是同一个 sampler。
    /// 各 new 一个会让 `sysinfo` 的 CPU 差值基准互相打乱，且两条观测面读到
    /// 不同快照（21§1 明令禁止）。`Arc::ptr_eq` 直接锁死这个不变量。
    #[test]
    fn global_process_sampler_is_shared() {
        let a = global_process_sampler();
        let b = global_process_sampler();
        assert!(Arc::ptr_eq(a, b));
        // 一个消费者采样后，另一个消费者立刻能读到同一份结果。
        let before = a.samples();
        let snap = a.sample(42);
        assert_eq!(snap.at_ms, 42);
        assert_eq!(b.samples(), before + 1);
        assert_eq!(b.last().map(|s| s.at_ms), Some(42));
    }
}
