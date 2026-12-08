//! 可疑成品标记（`docs/2-分层设计/10-L3录制核心.md` §7.8、`12-L3.5磁盘生命周期.md` §9.2）。
//!
//! # 为什么用旁路文件而不是状态库字段
//!
//! 判可疑发生在合并收尾那一刻，而「按可疑优先淘汰」发生在 janitor 扫描时——
//! 两处相隔几天，中间进程会重启。标记必须能跨重启存活，且**必须与媒体文件
//! 同生共死**：媒体被挪到 `damaged/`、被手工改名、被用户删掉，标记都该跟着走
//! 或一起消失。
//!
//! 旁路文件 `{media}.suspect` 天然满足这两点：跟着文件走（同目录同前缀），
//! 文件没了标记就是孤儿（扫描时自然忽略）。塞进状态库反而要维护「记录存在
//! 但文件不在」的清理逻辑，而那正是本项目最想避免的一类不一致。
//!
//! # 为什么标记不能自动触发删除
//!
//! 质量校验是启发式的：`avg_frame_rate` 声明值与实测帧数的偏差在变帧率源上
//! 完全正常，`-count_frames` 也会因为短片段把好片判成可疑。所以标记只影响
//! **淘汰顺序**，不影响留存与否——真删不删由 `retention` 配额决定。
//!
//! # 为什么放在 `vigilrec-state` 而不是 `vigilrec-capture`
//!
//! 写标记的是 `capture`（合并收尾），读标记的是 `capture::janitor`（淘汰排序）
//! **和** `vigilrec-post`（列表展示）。`post` 不依赖 `capture`（依赖方向
//! `capture → post`），所以这份最底层的文件约定必须落在两者共同的依赖
//! `vigilrec-state` 上；放在 `capture` 会让 `post` 被迫复制一份口径，
//! 两边一旦漂移，列表显示「可疑」而淘汰按「正常」排，比不标更糟。

use std::path::{Path, PathBuf};

/// 标记文件后缀。
pub const SUSPECT_SUFFIX: &str = "suspect";

/// 标记文件路径（`{media}.suspect`）。
pub fn marker_path(media: &Path) -> PathBuf {
    let mut s = media.as_os_str().to_os_string();
    s.push(".");
    s.push(SUSPECT_SUFFIX);
    PathBuf::from(s)
}

/// 打标记（覆盖写，原子替换）。
///
/// `reasons` 逐行落盘，方便人工复核时直接 `cat`。
pub fn mark(media: &Path, reasons: &[String]) -> std::io::Result<PathBuf> {
    let marker = marker_path(media);
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = if reasons.is_empty() {
        String::new()
    } else {
        let mut s = reasons.join("\n");
        s.push('\n');
        s
    };
    // 先写临时文件再 rename：半截标记会被误读成「有标记但没原因」
    let tmp = marker.with_extension(format!("{SUSPECT_SUFFIX}.tmp"));
    std::fs::write(&tmp, body.as_bytes())?;
    std::fs::rename(&tmp, &marker)?;
    Ok(marker)
}

/// 是否已标记。
pub fn is_marked(media: &Path) -> bool {
    marker_path(media).is_file()
}

/// 读标记原因（未标记返回空）。
pub fn reasons(media: &Path) -> Vec<String> {
    match std::fs::read_to_string(marker_path(media)) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// 清除标记（文件不存在也算成功）。
pub fn clear(media: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(marker_path(media)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn marker_path_appends_suffix() {
        let p = marker_path(Path::new("/a/b/c.mp4"));
        assert_eq!(p, PathBuf::from("/a/b/c.mp4.suspect"));
    }

    #[test]
    fn mark_then_read_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("x.mp4");
        std::fs::write(&media, b"v").unwrap();
        assert!(!is_marked(&media));
        assert!(reasons(&media).is_empty());

        mark(&media, &["掉帧率 33%".into(), "黑屏 12s".into()]).unwrap();
        assert!(is_marked(&media));
        let r = reasons(&media);
        assert_eq!(r, vec!["掉帧率 33%", "黑屏 12s"]);
    }

    #[test]
    fn mark_is_idempotent_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("x.mp4");
        mark(&media, &["first".into()]).unwrap();
        mark(&media, &["second".into()]).unwrap();
        assert_eq!(reasons(&media), vec!["second"]);
        // 不留临时文件
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn empty_reasons_still_marks() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("x.mp4");
        mark(&media, &[]).unwrap();
        assert!(is_marked(&media));
        assert!(reasons(&media).is_empty());
    }

    #[test]
    fn clear_removes_marker_and_tolerates_absence() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("x.mp4");
        mark(&media, &["x".into()]).unwrap();
        clear(&media).unwrap();
        assert!(!is_marked(&media));
        // 再清一次也不报错
        clear(&media).unwrap();
    }

    #[test]
    fn marker_follows_media_rename() {
        // 成品搬到 damaged/ 时标记要一起走——这是「旁路文件跟文件走」的核心
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a.mp4");
        std::fs::write(&media, b"v").unwrap();
        mark(&media, &["可疑".into()]).unwrap();

        let moved = dir.path().join("damaged-a.mp4");
        std::fs::rename(&media, &moved).unwrap();
        std::fs::rename(marker_path(&media), marker_path(&moved)).unwrap();

        assert!(!is_marked(&media));
        assert!(is_marked(&moved));
        assert_eq!(reasons(&moved), vec!["可疑"]);
    }

    #[test]
    fn missing_media_has_no_marker() {
        let dir = tempfile::tempdir().unwrap();
        let ghost = dir.path().join("nope.mp4");
        assert!(!is_marked(&ghost));
        assert!(reasons(&ghost).is_empty());
    }
}
