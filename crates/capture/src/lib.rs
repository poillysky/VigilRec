//! vigilrec-capture：录制核心 facade（L3）。
//!
//! L3a（热落盘）在 [`vigilrec_capture_core`]，L3b（冷归档）在
//! [`vigilrec_capture_archive`]。本 crate 只做重导出，**对外 API 不变**：
//! 上层 `app`/`httpd`/`agora`/`bigo` 继续按 `vigilrec_capture::<item>` 使用。
//!
//! BT/torrent/magnet 下载：crates/ 下无 torrent/magnet/bt 实现，口径为
//! 「首版不落地，文档已裁决为预留」；本 crate 不提供 torrent 入口，也不造空壳生产调用点。

pub use vigilrec_capture_archive::*;
pub use vigilrec_capture_core::*;

// 可疑标记的实现在 `vigilrec_state::suspect`（post 也要读，不能只放在 capture），
// 这里保持同名转出，capture 内部与历史调用点无需改路径。
pub use vigilrec_state::suspect::{
    clear as clear_suspect, is_marked as is_suspect, mark as mark_suspect, marker_path,
    reasons as suspect_reasons, SUSPECT_SUFFIX,
};
