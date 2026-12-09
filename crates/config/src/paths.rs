//! 路径派生的唯一实现。
//!
//! 这里只放「由已有路径推同一文件组的其它路径」这类**格式约定**，不拼业务目录
//! （staging/archive 的目录结构仍归 `state::layout`）。
//!
//! 为什么必须唯一：媒体与索引必须共用同一个 `<stem>`。`state::layout` 里手拼
//! `format!("{stem}.idx")`、`media::writer` 里 `with_extension("idx")`、恢复侧
//! 再写一遍，一旦某处改了扩展名规则，恢复就会把索引当成孤儿文件删掉。

use std::path::{Path, PathBuf};

/// 分片索引路径：`<stem>.<任意媒体后缀>` → `<stem>.idx`。
#[must_use]
pub fn index_path(media: &Path) -> PathBuf {
    media.with_extension("idx")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_replaces_any_media_extension() {
        assert_eq!(
            index_path(Path::new("/m/a/room_20260101_120000-P00.mp4")),
            PathBuf::from("/m/a/room_20260101_120000-P00.idx")
        );
        assert_eq!(
            index_path(Path::new("/m/a/x.flv")),
            PathBuf::from("/m/a/x.idx")
        );
        assert_eq!(
            index_path(Path::new("/m/a/x.ts")),
            PathBuf::from("/m/a/x.idx")
        );
    }
}
