//! 媒体文件后缀的**唯一真相源**。
//!
//! # 为什么要有这个模块
//!
//! 「本项目产出的媒体文件后缀有哪些」是一个事实，但历史上被
//! `capture-archive`（staging 恢复扫描）、`app`（后处理入队判定）、
//! `state`（对账扫描）三个 crate 各写了一份清单，且谁都不全：
//!
//! - `capture-archive::MEDIA_EXTENSIONS` 曾有 `mp4,flv,h264,ogg`，漏 `ts/mkv`；
//! - `app::is_media_file` 曾有 `mp4,flv,ts,mkv`，漏 `h264/ogg`；
//! - `state::VIDEO_EXTENSIONS` 曾有 `mp4,mkv,ts,avi,mov`，漏 `flv/h264/ogg`。
//!
//! 结果是：恢复侧能认的产物、后处理侧不认，裸流孤儿（`.h264/.ogg`）被系统
//! 无视——正是「多份清单各写各的、改一处漏一处」的典型漏项事故。
//!
//! # 设计
//!
//! 本模块只声明**分类全集**（每组字段的物理含义固定），各 crate 按自己需要的
//! 子集从这里的常量派生，禁止再在别处手写后缀字符串数组。分类：
//!
//! - [`CONTAINER_VIDEO`]：容器化成品视频（mp4/ts/flv）——`ContainerKind::as_str`
//!   与 `sources::Container` 实际落盘的后缀。
//! - [`RAW_VIDEO`]：Agora 录制产出的裸视频流（h264，无容器封装）。
//! - [`RAW_AUDIO`]：Agora 录制产出的裸音频流（ogg/Opus）。
//! - [`SEGMENT`]：HLS/fMP4 分片（m4s/ts）——**目录级**中间产物，不等同成品。
//! - [`PREVIEW`]：封面/预览图（jpg/jpeg/png/webp/sprite）——`fs_watch` 防抖档位用。
//!
//! 「成品视频文件」= [`CONTAINER_VIDEO`] ∪ [`RAW_VIDEO`]（见 [`ARTIFACT_VIDEO`]）。

/// 容器化成品视频后缀（`ContainerKind::as_str` / `sources::Container` 落盘）。
pub const CONTAINER_VIDEO: &[&str] = &["mp4", "ts", "flv"];

/// Agora 录制产出的裸视频流后缀（无容器封装，`session.rs` `set_extension("h264")`）。
pub const RAW_VIDEO: &[&str] = &["h264"];

/// Agora 录制产出的裸音频流后缀（`session.rs` `set_extension("ogg")`）。
pub const RAW_AUDIO: &[&str] = &["ogg"];

/// 容器化成品与裸流视频之并：一个「独立成品视频文件」的全部合法后缀。
pub const ARTIFACT_VIDEO: &[&str] = &["mp4", "ts", "flv", "h264"];

/// 对账扫描认的「独立视频文件」后缀：本项目产物全集（[`ARTIFACT_VIDEO`]）
/// **并上**历史/兼容容器（`mkv` / `avi` / `mov`）。
///
/// 对账（`state::reconcile`）扫的是磁盘上已存在的文件，用户硬盘里可能有旧版本
/// 或手动放入的 `.mkv/.avi/.mov`，对账也要认，否则会把它们当孤儿清理。因此这份
/// 比 [`ARTIFACT_VIDEO`] 宽，多出永不产出但要兼容的三种。
pub const RECONCILE_VIDEO: &[&str] = &["mp4", "ts", "flv", "h264", "mkv", "avi", "mov"];

/// staging / 归档目录里「媒体产物」全集（成品 + 裸流音视频）。
///
/// 恢复扫描（`capture-archive::recover`）用它判断某个文件是不是媒体，避免把
/// `.h264/.ogg` 裸流当垃圾无视。
pub const MEDIA_ARTIFACTS: &[&str] = &["mp4", "ts", "flv", "h264", "ogg"];

/// HLS / fMP4 分片后缀（**目录级分片**，不等同成品；`state::SEGMENT_EXTENSIONS`）。
pub const SEGMENT: &[&str] = &["m4s", "ts"];

/// 封面 / 预览图后缀（`httpd::fs_watch` 防抖档位用）。
pub const PREVIEW: &[&str] = &["jpg", "jpeg", "png", "webp", "sprite"];

/// 判一个扩展名（不带点、任意大小写）是否属于给定集合。
#[must_use]
pub fn ext_in(set: &[&str], ext: &str) -> bool {
    set.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// 媒体 / 文本产物后缀 → MIME 类型的唯一映射。
///
/// 历史上 `httpd::data_api::content_type_for`（HTTP `Content-Type`）与
/// `notify::upload::mime_for`（Telegram 上传 MIME）各写一份，且已经漂移：
/// httpd 那份漏了 `gif/vtt/json/txt`。两份描述的是同一事实（某后缀 → MIME），
/// 统一到这里，两侧都查本表，避免再次漂移。
///
/// 未收录的后缀一律回落 `application/octet-stream`（Telegram 也接受它）。
pub const MIME_UNKNOWN: &str = "application/octet-stream";

/// 按扩展名（可带点 / 任意大小写）查 MIME；未收录返回 [`MIME_UNKNOWN`]。
#[must_use]
pub fn mime_for_ext(ext: &str) -> &'static str {
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    match e.as_str() {
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => MIME_UNKNOWN,
    }
}

/// 按文件名（取最后一个点后的扩展名）查 MIME。
#[must_use]
pub fn mime_for_name(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    mime_for_ext(ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_video_is_container_plus_raw() {
        let mut want: Vec<&str> = CONTAINER_VIDEO.to_vec();
        want.extend_from_slice(RAW_VIDEO);
        let mut got = ARTIFACT_VIDEO.to_vec();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn media_artifacts_covers_raw_streams() {
        // 裸流 h264/ogg 必须在媒体产物全集里，否则恢复扫描会漏掉它们。
        assert!(MEDIA_ARTIFACTS.contains(&"h264"));
        assert!(MEDIA_ARTIFACTS.contains(&"ogg"));
        // 成品容器也在。
        for e in CONTAINER_VIDEO {
            assert!(MEDIA_ARTIFACTS.contains(e));
        }
    }

    #[test]
    fn ext_in_is_case_insensitive() {
        assert!(ext_in(CONTAINER_VIDEO, "MP4"));
        assert!(ext_in(RAW_AUDIO, "OGG"));
        assert!(!ext_in(SEGMENT, "mp4"));
    }
}
