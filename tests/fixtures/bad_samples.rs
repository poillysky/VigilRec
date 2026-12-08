//! 黄金样本校验：`tests/fixtures/bad/` 里的损坏样本必须被**明确拒绝**。
//!
//! 这些样本是照着真实故障现场造的：CDN 返回 HTML 错误页、清单被截断、
//! 主/媒体清单混写、分片 URL 带路径穿越、分片只下了前半截。
//! 断言的都是「解析器报错」而不是「尽力解析出一点东西」——
//! 后者会让上层拿着半份清单去下载一堆 404，最终产出一个 0 秒成品。

#[path = "../support/mod.rs"]
mod support;

use support::*;
use vigilrec_media::m3u8::parse_media_playlist;

/// 读一个损坏样本。
fn bad(name: &str) -> String {
    std::fs::read_to_string(fixtures_dir().join("bad").join(name)).expect("bad fixture")
}

const BASE: &str = "https://cdn.example.test/hls/";

/// CDN 返回 HTML 错误页 → 必须报 `NotPlaylist`。
#[test]
fn html_error_page_is_not_a_playlist() {
    let err = parse_media_playlist(&bad("not_a_playlist.m3u8"), BASE, None)
        .expect_err("HTML 不该被当清单解析");
    assert!(
        matches!(err, vigilrec_media::m3u8::M3u8Error::NotPlaylist),
        "应报 NotPlaylist，实得 {err:?}"
    );
}

/// 缺 `#EXT-X-VERSION` 但结构合法 → 允许解析（很多 CDN 不写 version）。
#[test]
fn missing_version_is_tolerated() {
    let pl = parse_media_playlist(&bad("no_endlist_no_version.m3u8"), BASE, None)
        .expect("无 version 应可解析");
    assert_eq!(pl.segments.len(), 1);
    assert_eq!(pl.segments[0].duration_ms, 2000);
    assert!(!pl.end_list, "没有 ENDLIST 就是直播");
}

/// 主清单与媒体清单混写 → 必须报 `MixedPlaylist`。
///
/// 判据在 `parse_playlist` 里（同时出现 `#EXT-X-STREAM-INF:` 与 `#EXTINF:`），
/// `parse_media_playlist` 是「已经确定是媒体清单」的入口，不看 master 标签。
#[test]
fn mixed_master_and_media_is_rejected() {
    let err = vigilrec_media::m3u8::parse_playlist(&bad("mixed_playlist.m3u8"), BASE, None)
        .expect_err("混写清单必须拒绝");
    assert!(
        matches!(err, vigilrec_media::m3u8::M3u8Error::MixedPlaylist),
        "应报 MixedPlaylist，实得 {err:?}"
    );
}

/// 分片 URL 带 `../` → **不得逃出 host**。
///
/// `../../../etc/passwd` 经 `url::Url::join` 会被规范成同 host 下的
/// `/etc/passwd`，这本身不构成越权（请求仍打到 CDN 自己身上），
/// 所以正确的断言不是「报错」而是「host 与 scheme 没变」——
/// 真正的穿越风险在**本地路径**（`PathGuard` / `resolve_within`）那一侧。
#[test]
fn traversal_segment_url_stays_on_the_same_host() {
    let pl = parse_media_playlist(&bad("traversal.m3u8"), BASE, None).expect("URL 解析本身不报错");
    let url = &pl.segments[0].url;
    assert!(
        url.starts_with("https://cdn.example.test/"),
        "不得逃出原 host：{url}"
    );
    assert!(!url.contains(".."), "拼接结果里不该留 `..`：{url}");
    // 对照：`file://` 必须被拒（这是真正能读本地文件的 scheme）。
    assert!(
        vigilrec_media::m3u8::resolve_url(BASE, "file:///etc/passwd").is_err(),
        "file:// 必须拒绝"
    );
}

/// 正常清单（带 ENDLIST）能被接受，作为对照。
#[test]
fn valid_playlist_still_parses() {
    let pl = parse_media_playlist(&read_playlist(&fmp4_dir()), BASE, None).expect("合法清单");
    assert_eq!(pl.segments.len(), 2);
    assert!(pl.end_list);
    assert_eq!(pl.target_duration_ms, 2000);
    // `#EXT-X-MAP` 的 init 必须挂在第一片上。
    assert!(
        pl.segments[0].init.is_some(),
        "第一片应带 init 引用：{:?}",
        pl.segments[0]
    );
}

/// 半截分片：字节数小于策略下限 → 必须判 Retry 而不是 Accept。
#[test]
fn truncated_segment_is_rejected_by_policy() {
    use vigilrec_media::policy::{SegmentPolicy, SegmentReject, SegmentResponse};
    let bytes =
        std::fs::read(fixtures_dir().join("bad").join("truncated_segment.m4s")).expect("fixture");
    assert_eq!(bytes.len(), 900, "样本应正好 900 字节");

    let policy = SegmentPolicy::default();
    // 900 字节 > min_bytes(512) → 这份样本按字节数其实是「可接受」的，
    // 真实截断靠 Content-Length 不符来发现，这里验证那条路径。
    let resp = SegmentResponse::new(200, &bytes).with_content_length(Some(34554));
    assert!(
        matches!(policy.judge(&resp), SegmentReject::Retry),
        "Content-Length 不符必须判 Retry"
    );

    // 长度也对上时，这份样本本身不会被字节数拦下——说明单靠体积检查
    // 抓不住截断，必须在下载层校验 Content-Length（这条注释就是证据）。
    let ok = SegmentResponse::new(200, &bytes).with_content_length(Some(900));
    assert!(
        matches!(policy.judge(&ok), SegmentReject::Accept),
        "长度一致时应放行"
    );
}

/// HTML 错误页伪装成分片 → 必须判 Permanent（重试也没用）。
#[test]
fn html_body_as_segment_is_permanent() {
    use vigilrec_media::policy::{SegmentPolicy, SegmentReject, SegmentResponse};
    let body = bad("not_a_playlist.m3u8");
    let resp = SegmentResponse::new(200, body.as_bytes());
    match SegmentPolicy::default().judge(&resp) {
        SegmentReject::Permanent => {}
        other => panic!("HTML 响应必须判 Permanent，实得 {other:?}"),
    }
}

/// 垃圾字节的 mp4：box 扫描应判「需要裁剪」而不是当成完整文件。
#[test]
fn garbage_mp4_needs_trimming() {
    use vigilrec_media::boxed::trim_incomplete_tail;
    let mut buf = std::fs::read(fixtures_dir().join("bad").join("garbage.mp4")).expect("fixture");
    let check = trim_incomplete_tail(&mut buf);
    assert!(
        check.needs_trim(),
        "无合法 box 的文件必须判需要裁剪：{check:?}"
    );
}

/// 四个损坏样本都必须真的存在（防止 fixture 被误删后测试静默通过）。
#[test]
fn all_bad_fixtures_exist() {
    for name in [
        "not_a_playlist.m3u8",
        "no_endlist_no_version.m3u8",
        "mixed_playlist.m3u8",
        "traversal.m3u8",
        "truncated_segment.m4s",
        "garbage.mp4",
        "endlist_missing.m3u8",
    ] {
        let p = fixtures_dir().join("bad").join(name);
        assert!(p.is_file(), "缺少损坏样本：{}", p.display());
        assert!(
            std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0) > 0,
            "样本不得为空：{}",
            p.display()
        );
    }
}
