//! 容量单位与换算的唯一入口。
//!
//! # 约定
//!
//! - `config.yml` 面向用户保留 `*_mb` / `*_gb` 字段（`docs/02` 契约，不许改名）。
//! - 进入代码后一律换成 `*_bytes`，换算只允许走本模块。
//! - 禁止再出现散落的 `1024 * 1024` / `1024.0`：单位口径一散，配置 20MB 在
//!   某个模块被当成 20×1000×1000 的事故只是时间问题。
//!
//! # 有符号配置值
//!
//! 配置里的 `i64` 用 [`mb_to_bytes_i64`] / [`gb_to_bytes_i64`]：`0` 与负数都
//! 记 0，由调用方按「0 = 不限」判语义，不要在这里替业务做决定。

/// 1 KiB 的字节数。
pub const KB: u64 = 1024;
/// 1 MiB 的字节数。
pub const MB: u64 = 1024 * KB;
/// 1 GiB 的字节数。
pub const GB: u64 = 1024 * MB;
/// 1 TiB 的字节数。
pub const TB: u64 = 1024 * GB;

/// MB → 字节（饱和，不溢出）。
#[must_use]
pub const fn mb_to_bytes(mb: u64) -> u64 {
    mb.saturating_mul(MB)
}

/// GB → 字节（饱和，不溢出）。
#[must_use]
pub const fn gb_to_bytes(gb: u64) -> u64 {
    gb.saturating_mul(GB)
}

/// 有符号 MB → 字节；`<= 0` 记 0。
#[must_use]
pub fn mb_to_bytes_i64(mb: i64) -> u64 {
    u64::try_from(mb.max(0)).unwrap_or(0).saturating_mul(MB)
}

/// 有符号 GB → 字节；`<= 0` 记 0。
#[must_use]
pub fn gb_to_bytes_i64(gb: i64) -> u64 {
    u64::try_from(gb.max(0)).unwrap_or(0).saturating_mul(GB)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_are_binary_and_saturating() {
        assert_eq!(mb_to_bytes(20), 20 * 1024 * 1024);
        assert_eq!(gb_to_bytes(2), 2 * 1024 * 1024 * 1024);
        assert_eq!(mb_to_bytes_i64(0), 0);
        assert_eq!(mb_to_bytes_i64(-5), 0);
        assert_eq!(gb_to_bytes_i64(-1), 0);
        assert_eq!(mb_to_bytes(u64::MAX), u64::MAX);
    }
}
