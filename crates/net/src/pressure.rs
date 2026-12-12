//! 网络压力水位（代理抖动 → 录制侧联动）。
//!
//! # 为什么要有这个全局量
//!
//! 分片下载的自适应并发（[`capture-core`] 的 `AdaptiveController`）只看
//! 「分片耗时」：代理已经抖到 2s，但分片还没超时，它还以为链路正常，继续
//! 按原并发把带宽打满，结果是整批分片一起变慢、一起超时、一起失败。
//!
//! 周期代理探测已经在量代理腿的真实往返延迟了（[`crate::proxy_probe`]），
//! 但没有下游消费。这里把最近一轮三腿探测的最差水位存成一个进程级水位，
//! 录制侧每次重算并发时读一次——**只做否决，不发请求、不阻塞**。
//!
//! # 为什么不做成配置
//!
//! 阈值是「代理正常往返」的工程常数（见 [`DEGRADED_MS`] / [`STRESSED_MS`]），
//! 不是用户可调策略；新增 `config.yml` 字段会动配置契约（`docs/02`），而这个量
//! 的语义只有「抖动时少开几路下载」，没有精度需求。真要调，改常量并同步
//! `docs/04` 即可。
//!
//! # 单调性
//!
//! 水位只降不涨：探测失败/延迟高 → 立即降档；探测恢复 → 回到 [`NetworkPressure::Normal`]。
//! 录制侧不是「恢复即回到满并发」，而是继续按 AIMD 每片 +1 慢慢爬回来，
//! 避免抖动刚结束就二次冲击。

use std::sync::atomic::{AtomicU8, Ordering};

/// 降档阈值（毫秒）：单腿往返超过它视为「链路吃紧」。
pub const DEGRADED_MS: i64 = 800;
/// 重降阈值（毫秒）：超过它视为「链路口径已崩」，并发直接减半。
pub const STRESSED_MS: i64 = 2_000;

/// 网络压力水位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NetworkPressure {
    /// 正常：不加限制。
    Normal = 0,
    /// 吃紧：并发压到 3/4。
    Degraded = 1,
    /// 崩：并发压到 1/2。
    Stressed = 2,
}

impl NetworkPressure {
    /// 由探测结果推算水位：失败直接判 [`Self::Stressed`]（拿不到延迟就无法判轻重）。
    pub fn from_probe(ok: bool, latency_ms: i64) -> Self {
        if !ok {
            return Self::Stressed;
        }
        Self::from_latency_ms(latency_ms)
    }

    /// 由往返延迟推算水位。
    pub fn from_latency_ms(latency_ms: i64) -> Self {
        if latency_ms >= STRESSED_MS {
            Self::Stressed
        } else if latency_ms >= DEGRADED_MS {
            Self::Degraded
        } else {
            Self::Normal
        }
    }

    /// 数值（用于原子存储与指标）。
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// 由数值还原；未知值按 [`Self::Normal`]（读侧容错，不许 panic）。
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Degraded,
            2 => Self::Stressed,
            _ => Self::Normal,
        }
    }

    /// 应用到目标并发：只压不抬，且不低于 1。
    ///
    /// 压力解除后**不**在这里抬回去——抬升交给自适应控制器的 AIMD。
    pub fn cap(self, target: usize) -> usize {
        let target = target.max(1);
        match self {
            Self::Normal => target,
            Self::Degraded => (target * 3 / 4).max(1),
            Self::Stressed => (target / 2).max(1),
        }
    }
}

/// 进程级水位（多房间共享：代理是同一份出口）。
static PRESSURE: AtomicU8 = AtomicU8::new(NetworkPressure::Normal as u8);

/// 读当前水位。
pub fn current() -> NetworkPressure {
    NetworkPressure::from_u8(PRESSURE.load(Ordering::Relaxed))
}

/// 写水位，返回是否发生变化（调用方据此决定要不要记日志/发事件）。
pub fn set(level: NetworkPressure) -> bool {
    let prev = PRESSURE.swap(level.as_u8(), Ordering::Relaxed);
    prev != level.as_u8()
}

/// 一轮多腿探测后取「最差」水位。
pub fn worst(levels: impl IntoIterator<Item = NetworkPressure>) -> NetworkPressure {
    levels.into_iter().max().unwrap_or(NetworkPressure::Normal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_thresholds_map_to_levels() {
        assert_eq!(
            NetworkPressure::from_latency_ms(50),
            NetworkPressure::Normal
        );
        assert_eq!(
            NetworkPressure::from_latency_ms(DEGRADED_MS),
            NetworkPressure::Degraded
        );
        assert_eq!(
            NetworkPressure::from_latency_ms(STRESSED_MS),
            NetworkPressure::Stressed
        );
        assert_eq!(
            NetworkPressure::from_latency_ms(9_999),
            NetworkPressure::Stressed
        );
    }

    #[test]
    fn probe_failure_is_stressed() {
        assert_eq!(
            NetworkPressure::from_probe(false, 10),
            NetworkPressure::Stressed
        );
        assert_eq!(
            NetworkPressure::from_probe(true, 10),
            NetworkPressure::Normal
        );
    }

    #[test]
    fn cap_shrinks_but_never_below_one() {
        assert_eq!(NetworkPressure::Normal.cap(8), 8);
        assert_eq!(NetworkPressure::Degraded.cap(8), 6);
        assert_eq!(NetworkPressure::Stressed.cap(8), 4);
        assert_eq!(NetworkPressure::Stressed.cap(1), 1);
        assert_eq!(NetworkPressure::Degraded.cap(0), 1);
    }

    #[test]
    fn worst_picks_highest_level() {
        assert_eq!(
            worst([NetworkPressure::Normal, NetworkPressure::Degraded]),
            NetworkPressure::Degraded
        );
        assert_eq!(
            worst([
                NetworkPressure::Normal,
                NetworkPressure::Stressed,
                NetworkPressure::Degraded
            ]),
            NetworkPressure::Stressed
        );
        assert_eq!(worst([]), NetworkPressure::Normal);
    }

    #[test]
    fn u8_roundtrip_and_unknown_is_normal() {
        for lv in [
            NetworkPressure::Normal,
            NetworkPressure::Degraded,
            NetworkPressure::Stressed,
        ] {
            assert_eq!(NetworkPressure::from_u8(lv.as_u8()), lv);
        }
        assert_eq!(NetworkPressure::from_u8(200), NetworkPressure::Normal);
    }
}
