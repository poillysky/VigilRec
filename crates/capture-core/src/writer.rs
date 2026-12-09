//! 单写线程落盘——实现已下沉到 [`vigilrec_media::writer`]。
//!
//! 放在 `media` 的原因：`bigo` / `agora` 的私有协议驱动也要落盘，而它们不能
//! 反向依赖 L3 的 `capture`。这里保持 `vigilrec_capture::writer::*` 路径不变。

pub use vigilrec_media::writer::*;
