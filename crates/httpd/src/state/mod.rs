//! 应用状态快照 + 单字段原子更新（`docs/2-分层设计/16-L7接入层.md` §12.3/§12.5、
//! `docs/1-架构/04-数据模型与API契约.md` §3.7，台账 L7-3/L7-4）。
//!
//! # 目录职责
//!
//! - [`view`]：四个切片的**只读投影**（`AppSnapshot` / `RoomView` / `PlatformView`）
//!   与 `build_snapshot`，连同切片名常量。
//! - [`whitelist`]：字段路径解析与显式白名单写入（`FieldPath` / `UpdateError` /
//!   `apply_update` / `MASK_TOKEN`）。
//! - [`editor`]：`ConfigEditor`，整次「读-改-校验-落盘」持锁并维护乐观锁版本。
//!
//! 对外仍是扁平路径 `vigilrec_httpd::state::*`（`crate::state::ConfigEditor` 等
//! 调用点无需改动）：具体实现下沉到子模块，由下面统一再导出。

mod editor;
mod view;
mod whitelist;

#[cfg(test)]
mod tests;

pub use editor::{ConfigEditor, UpdateOutcome};
pub use view::{
    build_snapshot, AppSnapshot, PlatformView, RoomView, SLICE_EVENTS, SLICE_PLATFORMS,
    SLICE_ROOMS, SLICE_SETTINGS, SNAPSHOT_EVENT_LIMIT,
};
pub use whitelist::{
    apply_update, is_mask_writeback, FieldPath, FieldUpdate, UpdateError, MASK_TOKEN,
};
