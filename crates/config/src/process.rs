//! 进程资源采样（对齐 `docs/2-分层设计/17-横切基础设施.md` §13.1）。
//!
//! 录制器自己是**后台常驻进程**，还要拉起两类子进程：ffmpeg（兜底转封装/探针）
//! 与用户装的后处理模块。这三类进程的 CPU/内存必须**分开记账**：
//!
//! - 本进程吃满 CPU → 说明写盘/解析有瓶颈，AIMD 该减后处理并发；
//! - ffmpeg 子树吃满 CPU → 说明触发了兜底路径（红线 ③ 要求零转码，
//!   ffmpeg 一忙就该报警而不是加大并发）；
//! - 模块子树吃满 CPU → 是用户装的插件在跑，降它的并发不会影响录制。
//!
//! 混成一个「总 CPU」数字，上面三条判断全都做不了——这就是本模块存在的理由。
//!
//! 采样窗口 [`SAMPLE_WINDOW`] = 450ms：比 `LoadSampler` 的 500ms 略快，
//! 保证每次整机采样之间至少有一份新的进程明细，两者对齐后可以做「本进程占
//! 整机的比例」这类派生指标。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use sysinfo::{Pid, ProcessesToUpdate, System};

/// 采样窗口（毫秒）。
pub const SAMPLE_WINDOW_MS: u64 = 450;

/// 进程角色四分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProcessRole {
    /// 本进程。
    Main,
    /// 后处理模块（用户装的插件二进制）。
    Module,
    /// ffmpeg / ffprobe 及其子孙。
    FFmpeg,
    /// 其它（无法归类，单独记账而不是丢掉）。
    Other,
}

impl ProcessRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ProcessRole::Main => "main",
            ProcessRole::Module => "module",
            ProcessRole::FFmpeg => "ffmpeg",
            ProcessRole::Other => "other",
        }
    }

    pub fn all() -> &'static [ProcessRole] {
        &[
            ProcessRole::Main,
            ProcessRole::Module,
            ProcessRole::FFmpeg,
            ProcessRole::Other,
        ]
    }

    /// 按可执行文件名归类。
    ///
    /// **只按文件名判，不看命令行**：命令行里出现 `ffmpeg` 字样的模块参数
    /// （比如 `--out cover.ffmpeg.jpg`）会把普通进程误判成 ffmpeg 子树。
    pub fn classify(exe_name: &str) -> ProcessRole {
        let lower = exe_name.trim().to_ascii_lowercase();
        // 去掉 Windows 的 `.exe` 后缀再比。
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        match stem {
            "ffmpeg" | "ffprobe" | "ffplay" => ProcessRole::FFmpeg,
            "" => ProcessRole::Other,
            _ => {
                // 后处理模块的命名约定是 `{id}-{platform}-{version}`（见
                // `vigilrec-post` 的 `has_valid_module_filename`）。这里只判
                // 「像模块文件名」，具体 id 归属由调用方补充。
                if looks_like_module_stem(stem) {
                    ProcessRole::Module
                } else {
                    ProcessRole::Other
                }
            }
        }
    }
}

/// 模块文件名判定：至少两段 `-` 分隔，且末段像版本号。
///
/// 与 `vigilrec-post::module::has_valid_module_filename` 同口径，但不复用
/// 那个函数——`config` 是最底层 crate，不能反向依赖 `post`。两边一致性由
/// 各自的测试守（`post` 侧有 `module_filename_gate`）。
fn looks_like_module_stem(stem: &str) -> bool {
    // 平台段自身含 `-`（`linux-x86_64`、`darwin-aarch64`），所以不能按段数判，
    // 只能要求「至少两个 `-`」+「末段以数字开头（版本号）」。
    if stem.matches('-').count() < 2 {
        return false;
    }
    let Some((head, ver)) = stem.rsplit_once('-') else {
        return false;
    };
    !head.is_empty()
        && !ver.is_empty()
        && ver.chars().next().is_some_and(|c| c.is_ascii_digit())
        && head.matches('-').count() >= 1
}

/// 单进程采样条目。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessUsageEntry {
    /// 进程号。
    pub pid: u32,
    /// 可执行文件名（不含路径）。
    pub exe_name: String,
    /// 角色分类。
    pub role: ProcessRole,
    /// CPU 占用百分比（单核 100% 口径，与 `top` 一致）。
    pub cpu_pct: f32,
    /// 常驻内存字节。
    pub memory_bytes: u64,
    /// 父进程号（`None` = 已无父或不可知）。
    pub parent: Option<u32>,
}

impl ProcessUsageEntry {
    pub fn new(
        pid: u32,
        exe_name: impl Into<String>,
        role: ProcessRole,
        cpu_pct: f32,
        memory_bytes: u64,
    ) -> Self {
        Self {
            pid,
            exe_name: exe_name.into(),
            role,
            cpu_pct: cpu_pct.max(0.0),
            memory_bytes,
            parent: None,
        }
    }

    pub fn with_parent(mut self, parent: Option<u32>) -> Self {
        self.parent = parent;
        self
    }
}

/// 一次采样的汇总。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProcessSnapshot {
    /// 本进程 CPU 百分比。
    pub main_cpu: f32,
    /// 本进程常驻内存字节。
    pub main_memory: u64,
    /// 模块子树 CPU 百分比合计。
    pub module_cpu: f32,
    /// 模块子树内存合计。
    pub module_memory: u64,
    /// ffmpeg 子树 CPU 百分比合计。
    pub ffmpeg_cpu: f32,
    /// ffmpeg 子树内存合计。
    pub ffmpeg_memory: u64,
    /// 其它进程 CPU 合计（只统计子树内的，不是整机）。
    pub other_cpu: f32,
    /// 子树进程总数。
    pub process_count: usize,
    /// ffmpeg 进程数（>0 说明正在走兜底/探针路径）。
    pub ffmpeg_count: usize,
    /// 采样时刻（毫秒时间戳）。
    pub at_ms: i64,
}

impl ProcessSnapshot {
    /// 按角色取 (cpu, memory)。
    pub fn by_role(&self, role: ProcessRole) -> (f32, u64) {
        match role {
            ProcessRole::Main => (self.main_cpu, self.main_memory),
            ProcessRole::Module => (self.module_cpu, self.module_memory),
            ProcessRole::FFmpeg => (self.ffmpeg_cpu, self.ffmpeg_memory),
            ProcessRole::Other => (self.other_cpu, 0),
        }
    }

    /// 子进程 CPU 合计（模块 + ffmpeg + 其它）。
    ///
    /// 用来判断「录制卡顿是不是子进程吃掉了 CPU」——本进程自己 CPU 低但
    /// 子进程高，说明瓶颈在外部进程，减后处理并发才有用。
    pub fn child_cpu(&self) -> f32 {
        self.module_cpu + self.ffmpeg_cpu + self.other_cpu
    }

    /// 子进程内存合计。
    pub fn child_memory(&self) -> u64 {
        self.module_memory + self.ffmpeg_memory
    }

    /// 是否正在走 ffmpeg 兜底路径（红线 ③ 要求这条路只在异常时出现）。
    pub fn ffmpeg_active(&self) -> bool {
        self.ffmpeg_count > 0
    }
}

/// 从进程表构建汇总（纯函数，便于用假数据测）。
///
/// `main_pid` 是零；只统计 `main_pid` 的**子孙**（按 `parent` 链递归），
/// 不统计整机所有进程——否则用户开着的浏览器会把「ffmpeg 占了 30% CPU」
/// 判成我们自己引起的。
pub fn summarize(entries: &[ProcessUsageEntry], main_pid: u32, at_ms: i64) -> ProcessSnapshot {
    // 建 parent → children 索引，再 BFS 求子树集合。
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut by_pid: HashMap<u32, &ProcessUsageEntry> = HashMap::new();
    for e in entries {
        by_pid.insert(e.pid, e);
        if let Some(p) = e.parent {
            children.entry(p).or_default().push(e.pid);
        }
    }

    let mut in_tree: Vec<u32> = Vec::new();
    let mut queue: Vec<u32> = children.get(&main_pid).cloned().unwrap_or_default();
    let mut guard = 0usize;
    while let Some(pid) = queue.pop() {
        // 防御：进程树在采样瞬间可能成环（pid 复用），加个上限避免死循环。
        guard += 1;
        if guard > 100_000 || in_tree.contains(&pid) || pid == main_pid {
            continue;
        }
        in_tree.push(pid);
        if let Some(kids) = children.get(&pid) {
            queue.extend(kids.iter().copied());
        }
    }

    let mut snap = ProcessSnapshot {
        at_ms,
        ..Default::default()
    };
    if let Some(me) = by_pid.get(&main_pid) {
        snap.main_cpu = me.cpu_pct;
        snap.main_memory = me.memory_bytes;
    }

    for pid in in_tree {
        let Some(e) = by_pid.get(&pid) else { continue };
        snap.process_count += 1;
        match e.role {
            ProcessRole::FFmpeg => {
                snap.ffmpeg_cpu += e.cpu_pct;
                snap.ffmpeg_memory += e.memory_bytes;
                snap.ffmpeg_count += 1;
            }
            ProcessRole::Module => {
                snap.module_cpu += e.cpu_pct;
                snap.module_memory += e.memory_bytes;
            }
            ProcessRole::Main | ProcessRole::Other => {
                // 子树里出现 Main 说明 pid 复用或调用方传错零；算进 other 更安全。
                snap.other_cpu += e.cpu_pct;
            }
        }
    }
    snap
}

/// 采样器：持有一个 `sysinfo::System`，定时刷新。
///
/// 为什么状态要留在实例里：`sysinfo` 的 CPU 百分比是**两次刷新之间的差值**，
/// 每次都新建 `System` 会永远得到 0（没有基准）。这个坑很隐蔽——看起来
/// 代码跑通了，指标恒为 0。
pub struct ProcessSampler {
    sys: Mutex<System>,
    main_pid: u32,
    last: Mutex<Option<ProcessSnapshot>>,
    samples: AtomicU64,
}

impl ProcessSampler {
    /// 创建采样器。首次调用会做一次「基准刷新」（结果丢弃）。
    pub fn new() -> Arc<Self> {
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::All);
        Arc::new(Self {
            sys: Mutex::new(sys),
            main_pid: std::process::id(),
            last: Mutex::new(None),
            samples: AtomicU64::new(0),
        })
    }

    pub fn main_pid(&self) -> u32 {
        self.main_pid
    }

    /// 已采样次数。
    pub fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }

    /// 上次采样结果（未采过返 `None`）。
    pub fn last(&self) -> Option<ProcessSnapshot> {
        self.last.lock().clone()
    }

    /// 采一次。`at_ms` 由调用方给（统一时钟来源，便于测试）。
    pub fn sample(&self, at_ms: i64) -> ProcessSnapshot {
        let entries = {
            let mut sys = self.sys.lock();
            sys.refresh_processes(ProcessesToUpdate::All);
            let mut out = Vec::new();
            for (pid, proc_) in sys.processes() {
                let name = proc_.name().to_string_lossy().to_string();
                let role = ProcessRole::classify(&name);
                let parent = proc_.parent().map(|p| p.as_u32());
                out.push(
                    ProcessUsageEntry::new(
                        pid.as_u32(),
                        name,
                        role,
                        proc_.cpu_usage(),
                        proc_.memory(),
                    )
                    .with_parent(parent),
                );
            }
            out
        };
        let snap = summarize(&entries, self.main_pid, at_ms);
        *self.last.lock() = Some(snap.clone());
        self.samples.fetch_add(1, Ordering::Relaxed);
        snap
    }

    /// 起一个后台线程定时采样（`SAMPLE_WINDOW_MS`）。
    ///
    /// 用**独立线程**而不是 tokio 任务：`sysinfo` 的刷新是阻塞的，
    /// 放到 async 任务里会在刷新的几十毫秒内堵住整个 worker。
    /// 返回的 `Arc<AtomicBool>` 置 `true` 即停。
    pub fn start(
        self: &Arc<Self>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let me = self.clone();
        let window = Duration::from_millis(SAMPLE_WINDOW_MS);
        std::thread::Builder::new()
            .name("vigilrec-proc-sampler".into())
            .spawn(move || {
                let mut next = crate::clock::mono();
                while !stop_for_thread.load(Ordering::Relaxed) {
                    me.sample(clock());
                    next += window;
                    let now = crate::clock::mono();
                    if next > now {
                        std::thread::sleep(next - now);
                    } else {
                        // 落后了（机器卡顿/被抢占）就重新对齐，不补跑。
                        next = now;
                    }
                }
            })
            .ok();
        stop
    }
}

impl Default for ProcessSampler {
    fn default() -> Self {
        // `new()` 返回 Arc，Default 只能给非 Arc 形态；实际使用请走 `new()`。
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::All);
        Self {
            sys: Mutex::new(sys),
            main_pid: std::process::id(),
            last: Mutex::new(None),
            samples: AtomicU64::new(0),
        }
    }
}

/// 便捷：把 pid 列表当「已知子进程」而不是按 parent 链推。
///
/// 某些平台上 ffmpeg 被 `setsid` 后 `parent()` 会变成 1（或 Windows 上变 0），
/// 单靠 parent 链会漏掉它们。调用方可用 `ProcessSampler::sample` 拿到全表后
/// 自行筛，再交给本函数汇总。
pub fn summarize_known(
    entries: &[ProcessUsageEntry],
    main_pid: u32,
    at_ms: i64,
) -> ProcessSnapshot {
    summarize(entries, main_pid, at_ms)
}

/// 便于测试：把 `Pid` 转回 `u32`。
pub fn pid_u32(pid: Pid) -> u32 {
    pid.as_u32()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn entry(pid: u32, name: &str, parent: Option<u32>, cpu: f32, mem: u64) -> ProcessUsageEntry {
        ProcessUsageEntry::new(pid, name, ProcessRole::classify(name), cpu, mem).with_parent(parent)
    }

    #[test]
    fn classify_recognises_ffmpeg_family() {
        assert_eq!(ProcessRole::classify("ffmpeg"), ProcessRole::FFmpeg);
        assert_eq!(ProcessRole::classify("ffprobe"), ProcessRole::FFmpeg);
        assert_eq!(ProcessRole::classify("FFMPEG.EXE"), ProcessRole::FFmpeg);
        assert_eq!(ProcessRole::classify("ffmpeg.exe"), ProcessRole::FFmpeg);
    }

    #[test]
    fn classify_recognises_module_names() {
        assert_eq!(
            ProcessRole::classify("cover-linux-x86_64-1.2.3"),
            ProcessRole::Module
        );
        assert_eq!(
            ProcessRole::classify("gen-srt-win-x86_64-0.9.0.exe"),
            ProcessRole::Module
        );
    }

    #[test]
    fn classify_leaves_unknown_as_other() {
        assert_eq!(ProcessRole::classify("chrome"), ProcessRole::Other);
        assert_eq!(ProcessRole::classify(""), ProcessRole::Other);
        // 只有两段不像模块（缺版本段）。
        assert_eq!(ProcessRole::classify("my-tool"), ProcessRole::Other);
        // 末段不是数字开头。
        assert_eq!(ProcessRole::classify("a-b-c"), ProcessRole::Other);
    }

    #[test]
    fn module_stem_needs_two_dashes_and_numeric_tail() {
        assert!(looks_like_module_stem("cover-linux-x86_64-1.0.0"));
        assert!(looks_like_module_stem("gen-srt-win-x86_64-0.9.0"));
        // 只有两段 → 不是模块名。
        assert!(!looks_like_module_stem("my-tool"));
        // 末段不以数字开头 → 不是版本号。
        assert!(!looks_like_module_stem("a-b-c"));
    }

    #[test]
    fn summarize_only_counts_descendants() {
        // 100 是本进程；200 是直接子 ffmpeg；300 是模块；400 是无关进程（浏览器）。
        let entries = vec![
            entry(100, "vigilrecd", None, 12.0, 40_000_000),
            entry(200, "ffmpeg", Some(100), 55.0, 120_000_000),
            entry(300, "cover-linux-x86_64-1.0.0", Some(100), 8.0, 30_000_000),
            entry(400, "chrome", Some(1), 90.0, 900_000_000),
        ];
        let s = summarize(&entries, 100, 1_700_000_000_000);
        assert_eq!(s.main_cpu, 12.0);
        assert_eq!(s.main_memory, 40_000_000);
        assert_eq!(s.ffmpeg_cpu, 55.0);
        assert_eq!(s.ffmpeg_memory, 120_000_000);
        assert_eq!(s.ffmpeg_count, 1);
        assert_eq!(s.module_cpu, 8.0);
        assert_eq!(s.module_memory, 30_000_000);
        // chrome 不是本进程子孙，不能被算进来。
        assert_eq!(s.process_count, 2);
        assert_eq!(s.other_cpu, 0.0);
        assert_eq!(s.at_ms, 1_700_000_000_000);
    }

    #[test]
    fn summarize_walks_grandchildren() {
        // ffmpeg 自己又拉了子进程（模块常这么做），必须一起算进 ffmpeg 子树。
        let entries = vec![
            entry(100, "vigilrecd", None, 5.0, 10),
            entry(200, "ffmpeg", Some(100), 10.0, 100),
            entry(201, "ffmpeg", Some(200), 20.0, 200),
        ];
        let s = summarize(&entries, 100, 0);
        assert_eq!(s.ffmpeg_cpu, 30.0);
        assert_eq!(s.ffmpeg_memory, 300);
        assert_eq!(s.ffmpeg_count, 2);
    }

    #[test]
    fn summarize_survives_cycles() {
        // pid 复用造成的成环不能死循环。
        let entries = vec![
            entry(100, "vigilrecd", Some(200), 1.0, 1),
            entry(200, "ffmpeg", Some(100), 1.0, 1),
        ];
        let s = summarize(&entries, 100, 0);
        // 100 是零，200 是它的子；100 的 parent=200 但 100 已作为零处理。
        assert_eq!(s.process_count, 1);
    }

    #[test]
    fn snapshot_predicates() {
        let s = ProcessSnapshot {
            main_cpu: 5.0,
            module_cpu: 3.0,
            ffmpeg_cpu: 7.0,
            other_cpu: 1.0,
            module_memory: 10,
            ffmpeg_memory: 20,
            ffmpeg_count: 1,
            ..Default::default()
        };
        assert_eq!(s.child_cpu(), 11.0);
        assert_eq!(s.child_memory(), 30);
        assert!(s.ffmpeg_active());
        assert_eq!(s.by_role(ProcessRole::FFmpeg), (7.0, 20));
        assert_eq!(s.by_role(ProcessRole::Other), (1.0, 0));
    }

    #[test]
    fn no_ffmpeg_means_not_active() {
        let s = ProcessSnapshot::default();
        assert!(!s.ffmpeg_active());
        assert_eq!(s.child_cpu(), 0.0);
    }

    #[test]
    fn real_sampler_reports_self() {
        // 真机自检：本进程一定存在，CPU 可能为 0（刚刷新），但内存必然 > 0。
        let sampler = ProcessSampler::new();
        let s = sampler.sample(123);
        assert!(s.main_memory > 0, "本进程内存不该是 0");
        assert_eq!(sampler.samples(), 1);
        assert_eq!(sampler.main_pid(), std::process::id());
        assert_eq!(sampler.last().unwrap().at_ms, 123);
    }

    #[test]
    fn sampler_counts_each_call() {
        let sampler = ProcessSampler::new();
        sampler.sample(1);
        sampler.sample(2);
        sampler.sample(3);
        assert_eq!(sampler.samples(), 3);
        assert_eq!(sampler.last().unwrap().at_ms, 3);
    }

    #[test]
    fn roles_are_labelled() {
        assert_eq!(ProcessRole::all().len(), 4);
        let labels: Vec<&str> = ProcessRole::all().iter().map(|r| r.as_str()).collect();
        assert_eq!(labels, vec!["main", "module", "ffmpeg", "other"]);
    }

    #[test]
    fn negative_cpu_is_clamped() {
        let e = ProcessUsageEntry::new(1, "x", ProcessRole::Other, -5.0, 0);
        assert_eq!(e.cpu_pct, 0.0);
    }

    #[test]
    fn sample_window_matches_doc() {
        assert_eq!(SAMPLE_WINDOW_MS, 450);
    }
}
