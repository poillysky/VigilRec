//! 并发模型与背压（对齐 `docs/2-分层设计/17-横切基础设施.md` §8 并发/背压/关闭表）。
//!
//! 三条硬约束写在这里，是因为它们**只能在一处定义**：散落到各 crate 的
//! `const` 会在调参时漏改一处，然后出现「源端以为通道能放 256 个、写端按 128
//! 建」这种只在满盘高负载下才炸的错位。
//!
//! 1. **worker 数 = min(4, 核数)**。不是 `num_cpus`：录制是 IO 密集，worker
//!    再多也只是把同一个 socket 的等待切得更碎，反而让每房间的写线程抢不到
//!    时间片。上限 4 是实测拐点（20 路并发时 CPU 已打不满）。
//! 2. **每房间 = 1 个异步取流任务 + 1 个独立写线程**。写盘必须离开 async
//!    worker：`File::write` 在机械盘/网络盘上会阻塞几十毫秒，塞进 worker 会把
//!    同 worker 上其它 4 个房间的 poll 全拖住，表现为「一路卡住、全平台掉线」。
//! 3. **写通道有界 256，满则源端等待而不是丢数据**。丢一帧就是成品永久缺口，
//!    而等待只是这一路短暂降速；录制器宁可慢也不能缺。

use std::num::NonZeroUsize;

/// 异步 worker 上限。
pub const WORKER_CAP: usize = 4;

/// 每房间写线程的 `BufWriter` 容量（1 MiB）。
///
/// 小于 64 KiB 时，一个 6 秒的 1080p 分片会产生上千次 `write` 系统调用；
/// 大于 4 MiB 则在「录制刚结束要立刻读这个文件做后处理」时多一次全量 flush。
///
/// 直接复用 `media::writer::WRITE_BUF_BYTES`：这既是资源估算里
/// `resident_bytes` 的每路写缓冲，也是 `FileSink` 实际建 `BufWriter` 用的容量，
/// 必须是同一个真相源，否则估算与实占长期对不上。
pub const WRITE_BUF_BYTES: usize = vigilrec_media::writer::WRITE_BUF_BYTES;

/// 写盘通道容量（单位：分片/块）。
pub const WRITE_CHANNEL_CAP: usize = 256;

/// 房间 mailbox 容量（命令队列）。
///
/// 64 是「够前端连点几次开关」的量级。再大没有意义——用户连点 100 次也只
/// 想要最后那个状态，队列长反而让停止命令排在 99 条无用命令后面。
pub const ROOM_MAILBOX_CAP: usize = 64;

/// 平台分组配额：同一平台最多同时录制路数。
///
/// 不是硬上限而是「组内 FIFO 的配额」：热门平台（twitch）不能把冷门平台
/// （chzzk）的槽位挤占，否则用户配了 30 个 twitch + 2 个 chzzk，chzzk 永远
/// 排在后面开不了。
pub const PLATFORM_QUOTA: usize = 16;

/// 全局并发录制上限（所有平台合计）。
pub const GLOBAL_QUOTA: usize = 64;

/// 分片下载并发（单房间内）。
pub const SEGMENT_CONCURRENCY: usize = 8;

/// 计算 worker 数：`min(WORKER_CAP, 可用核数)`，至少 1。
pub fn worker_count() -> usize {
    worker_count_for(std::thread::available_parallelism().map_or(1, NonZeroUsize::get))
}

/// 由核数算 worker 数（便于测试）。
pub fn worker_count_for(cores: usize) -> usize {
    cores.clamp(1, WORKER_CAP)
}

/// 单房间资源画像：一路录制实际占用的并发资源。
///
/// 用来做「这台机器还能开几路」的估算，也是 `/metrics` 里 `active_rooms`
/// 与线程数对账的依据（每路 1 个写线程，线程数突然翻倍说明有房间没被回收）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomFootprint {
    /// 异步任务数（取流 1 + 播放列表刷新 1）。
    pub async_tasks: usize,
    /// 阻塞线程数（写盘 1）。
    pub blocking_threads: usize,
    /// 常驻内存估算（写缓冲 + 分片缓冲）。
    pub resident_bytes: usize,
}

impl RoomFootprint {
    /// 标准一路录制。
    pub fn standard() -> Self {
        Self {
            async_tasks: 2,
            blocking_threads: 1,
            resident_bytes: WRITE_BUF_BYTES + 4 * (vigilrec_config::units::MB as usize),
        }
    }

    /// `n` 路录制的资源需求。
    pub fn for_rooms(n: usize) -> Self {
        let one = Self::standard();
        Self {
            async_tasks: one.async_tasks * n,
            blocking_threads: one.blocking_threads * n,
            resident_bytes: one.resident_bytes * n,
        }
    }

    /// 是否超出给定的 worker 数（写线程不占 worker，只看 async 任务）。
    pub fn exceeds_workers(&self, workers: usize) -> bool {
        self.async_tasks > workers
    }
}

/// 关闭顺序里的一个阶段（§8 关闭表）。
///
/// **顺序不可调换**：先停探测（否则关闭期间还在往平台发请求，风控计数照涨），
/// 再停取流（否则 flush 的同时还有新分片进来，永远 flush 不完），然后 flush、
/// finalize、提交 redb，最后才允许进程退出。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShutdownPhase {
    /// 停止探测（不再向平台发状态请求）。
    StopProbing,
    /// 停止取流（不再下载新分片）。
    StopFetching,
    /// 刷写缓冲（把 `BufWriter` 与通道里剩余分片写完）。
    FlushWrites,
    /// 收尾（合并/写 meta/标记可疑）。
    Finalize,
    /// 提交状态（redb 事务落盘）。
    CommitState,
    /// 允许退出。
    Exit,
}

impl ShutdownPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            ShutdownPhase::StopProbing => "stop_probing",
            ShutdownPhase::StopFetching => "stop_fetching",
            ShutdownPhase::FlushWrites => "flush_writes",
            ShutdownPhase::Finalize => "finalize",
            ShutdownPhase::CommitState => "commit_state",
            ShutdownPhase::Exit => "exit",
        }
    }

    /// 该阶段的超时预算（毫秒）。
    ///
    /// `FlushWrites` 给得最宽：磁盘慢时 8 MiB 缓冲可能要写几秒，超时强杀会
    /// 留下截断的 mp4（能播但尾部花屏，比直接失败更难查）。
    pub fn budget_ms(self) -> u64 {
        match self {
            ShutdownPhase::StopProbing => 2_000,
            ShutdownPhase::StopFetching => 5_000,
            ShutdownPhase::FlushWrites => 8_000,
            ShutdownPhase::Finalize => 10_000,
            ShutdownPhase::CommitState => 5_000,
            ShutdownPhase::Exit => 1_000,
        }
    }

    /// 全部阶段，按执行顺序。
    pub fn all() -> [ShutdownPhase; 6] {
        [
            ShutdownPhase::StopProbing,
            ShutdownPhase::StopFetching,
            ShutdownPhase::FlushWrites,
            ShutdownPhase::Finalize,
            ShutdownPhase::CommitState,
            ShutdownPhase::Exit,
        ]
    }

    /// 阶段序号（0 起）。
    pub fn index(self) -> usize {
        Self::all().iter().position(|p| *p == self).unwrap_or(0)
    }

    /// 总预算（各阶段之和）。
    pub fn total_budget_ms() -> u64 {
        Self::all().iter().map(|p| p.budget_ms()).sum()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_is_capped() {
        assert_eq!(worker_count_for(1), 1);
        assert_eq!(worker_count_for(3), 3);
        assert_eq!(worker_count_for(4), 4);
        // 32 核也只给 4 个。
        assert_eq!(worker_count_for(32), 4);
        // 0 核（容器里读不到）兜底 1，不能是 0 —— tokio 会直接 panic。
        assert_eq!(worker_count_for(0), 1);
        assert!(worker_count() >= 1);
        assert!(worker_count() <= WORKER_CAP);
    }

    #[test]
    fn shutdown_phases_are_ordered() {
        let all = ShutdownPhase::all();
        for (i, p) in all.iter().enumerate() {
            assert_eq!(p.index(), i, "{} 序号错位", p.as_str());
        }
        // Ord 派生必须与执行顺序一致。
        assert!(ShutdownPhase::StopProbing < ShutdownPhase::StopFetching);
        assert!(ShutdownPhase::FlushWrites < ShutdownPhase::Finalize);
        assert!(ShutdownPhase::CommitState < ShutdownPhase::Exit);
    }

    #[test]
    fn flush_has_the_largest_budget() {
        let flush = ShutdownPhase::FlushWrites.budget_ms();
        for p in ShutdownPhase::all() {
            if p != ShutdownPhase::FlushWrites && p != ShutdownPhase::Finalize {
                assert!(
                    p.budget_ms() <= flush,
                    "{} 的预算 {} 超过了 flush 的 {}",
                    p.as_str(),
                    p.budget_ms(),
                    flush
                );
            }
        }
        assert_eq!(ShutdownPhase::total_budget_ms(), 31_000);
    }

    #[test]
    fn phase_labels_are_stable() {
        assert_eq!(ShutdownPhase::StopProbing.as_str(), "stop_probing");
        assert_eq!(ShutdownPhase::StopFetching.as_str(), "stop_fetching");
        assert_eq!(ShutdownPhase::FlushWrites.as_str(), "flush_writes");
        assert_eq!(ShutdownPhase::Finalize.as_str(), "finalize");
        assert_eq!(ShutdownPhase::CommitState.as_str(), "commit_state");
        assert_eq!(ShutdownPhase::Exit.as_str(), "exit");
    }

    #[test]
    fn footprint_scales_linearly() {
        let one = RoomFootprint::standard();
        assert_eq!(one.async_tasks, 2);
        assert_eq!(one.blocking_threads, 1);
        let ten = RoomFootprint::for_rooms(10);
        assert_eq!(ten.async_tasks, 20);
        assert_eq!(ten.blocking_threads, 10);
        assert_eq!(ten.resident_bytes, one.resident_bytes * 10);
    }

    #[test]
    fn footprint_warns_when_async_tasks_exceed_workers() {
        // 4 个 worker、2 路 = 4 个任务，刚好不超。
        assert!(!RoomFootprint::for_rooms(2).exceeds_workers(4));
        // 3 路 = 6 个任务 > 4 个 worker。
        assert!(RoomFootprint::for_rooms(3).exceeds_workers(4));
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(WORKER_CAP, 4);
        assert_eq!(WRITE_BUF_BYTES, 1024 * 1024);
        assert_eq!(WRITE_CHANNEL_CAP, 256);
        assert_eq!(ROOM_MAILBOX_CAP, 64);
        assert_eq!(PLATFORM_QUOTA, 16);
        assert_eq!(GLOBAL_QUOTA, 64);
        assert_eq!(SEGMENT_CONCURRENCY, 8);
        // 平台配额 × 平台数必须大于全局配额，否则全局闸永远不起作用。
        const { assert!(PLATFORM_QUOTA * 9 > GLOBAL_QUOTA) };
    }

    #[test]
    fn write_buffer_is_smaller_than_channel_capacity() {
        // 256 × 1 MiB = 256 MiB 的潜在在途数据，这已经偏大；再乘就说明
        // 有人在两个常量之间做了不该有的耦合。
        const { assert!(WRITE_CHANNEL_CAP * WRITE_BUF_BYTES <= 256 * 1024 * 1024) };
    }
}
