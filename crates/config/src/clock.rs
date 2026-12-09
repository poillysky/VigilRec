//! 全项目唯一时钟入口（`docs/01` Infra）。
//!
//! # 为什么必须唯一
//!
//! 以前每个 crate 各写一份 `now_ms()`（`net`、`state::disk`、`capture::janitor`、
//! `app::disk_guard`、`bigo`、`mtproto`…），外加若干处直接 `SystemTime::now()`。
//! 它们对「时钟回拨」的处理各不相同：有的 `unwrap_or(0)`，有的转 `u64`，有的
//! 截断成 `u32`。回拨一旦发生，同一时刻在不同模块得到不同时间戳，退避/冷却
//! 判断会互相矛盾，分片文件名与 DB `started_at` 也会错位。
//!
//! 现在只允许本模块调用 `SystemTime::now()` / `Instant::now()`；其它模块一律
//! 走这里。`crates/config/tests/clock_singleton.rs` 扫源码兜底。
//!
//! # 墙钟 vs 单调时钟
//!
//! - **墙钟**（[`wall`] / [`wall_ms`] / [`wall_secs`] / [`wall_nanos`]）：命名、
//!   展示、落库时间戳。受系统时间调整影响，允许跳变。
//! - **单调时钟**（[`mono`]）：超时、限流、耗时统计。**不得**用于展示或落库。
//!
//! 墙钟早于 1970 时返回负值而不是 0：0 会让所有 `now - cooldown` 判断失效。

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 当前墙钟时刻。
#[must_use]
pub fn wall() -> SystemTime {
    SystemTime::now()
}

/// 当前 Unix 毫秒；时钟早于 1970 时返回负值（保持相对顺序）。
#[must_use]
pub fn wall_ms() -> i64 {
    match wall().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// 当前 Unix 秒；时钟早于 1970 时返回负值。
#[must_use]
pub fn wall_secs() -> i64 {
    match wall().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

/// 当前 Unix 纳秒（无符号）。只用于唯一后缀/随机种子，不用于时间比较。
#[must_use]
pub fn wall_nanos() -> u128 {
    wall()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 单调时钟当前时刻（计时、超时判断专用）。
#[must_use]
pub fn mono() -> Instant {
    Instant::now()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn wall_units_are_consistent() {
        let ms = wall_ms();
        assert!(ms > 1_600_000_000_000, "墙钟毫秒应在 2020 之后：{ms}");
        assert!((wall_secs() - ms / 1000).abs() <= 1);
        assert!(wall_nanos() > 0);
    }

    #[test]
    fn wall_is_non_decreasing() {
        let a = wall_ms();
        let b = wall_ms();
        assert!(b >= a);
    }

    #[test]
    fn mono_advances() {
        let start = mono();
        std::thread::sleep(Duration::from_millis(2));
        assert!(start.elapsed() >= Duration::from_millis(1));
    }
}
