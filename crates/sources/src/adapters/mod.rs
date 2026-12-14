//! 平台适配器实现集合。
pub mod agora;
pub mod amateurtv;
pub mod baoyu;
pub mod baoyu_crypto;
pub mod bigo;
pub mod cam4;
pub mod camsoda;
pub mod chaturbate;
pub mod douyin;
pub mod douyin_abogus;
pub mod duocai;
pub mod duocai_agora;
pub mod fc2;
pub mod fc2_ws_keepalive;
pub mod generic;
pub mod list_cache;
pub mod pandatv;
pub mod room_list;
pub mod soop;
pub mod stripchat;

pub use room_list::{supports_room_list, RoomSummary};
