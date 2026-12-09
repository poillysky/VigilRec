//! L1-7 三态轮次结果 `RoundOutcome`（形状已下沉 `contract`，见 docs/01 A4）。
//!
//! 本模块只保留历史路径 `vigilrec_sources::roundoutcome::RoundOutcome`，
//! 避免 `capture`/外部调用面被迫改名。

pub use vigilrec_contract::RoundOutcome;
