//! 当前毫秒时间戳（C11）。
//!
//! `SystemTime::duration_since(UNIX_EPOCH)` 在时钟被回拨时会 `Err`；回退到 0
//! 会让所有「`now - cooldown`」判断失效（变负数，看起来全在冷却中）。
//! 这里用**负偏差**保持相对顺序，供冷却/退避/时间戳统一取用。

/// 当前 Unix 毫秒；时钟早于 1970 时返回负值。
///
/// 唯一实现在 [`vigilrec_config::clock`]；这里保留 `vigilrec_net::now_ms`
/// 路径给 sources 等既有调用方，避免一次性改爆 import。
pub fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_non_decreasing() {
        let a = now_ms();
        let b = now_ms();
        assert!(b >= a);
        assert!(a > 1_600_000_000_000);
    }
}
