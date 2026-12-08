//! 分片 CDN 候选生成（对齐 girlscam `sources/src/cdn.rs::hls_cdn_candidates`）。
//!
//! stripchat 的分片分布在多个 doppiocdn TLD 上，同一分片在每条 TLD 的路径形态不同
//! （`b-hls-{node}.doppiocdn.live/hls/{rest}` ↔ `media-hls.{tld}/b-hls-{node}/{rest}`）。
//! 主分片一旦在源地址失败，就按本函数给出的候选跨 TLD 并发竞速兜底，
//! 避免「源节点抖动就整段录不下去」。
//!
//! 本函数**纯字符串改写**（不引 `url` crate）：识别 scheme://host/path 三段再按形态改写。

use std::collections::HashSet;

/// stripchat 分片可能出现的全部 CDN TLD。
pub const STRIPCHAT_TLDS: &[&str] = &[
    "doppiocdn.com",
    "doppiocdn.media",
    "doppiocdn.net",
    "doppiocdn.org",
    "doppiocdn.live",
];

/// 生成某平台分片 URL 的跨 TLD 候选（**不含源 URL 本身**）。
///
/// 返回 `(tld 标签, 改写后的完整 URL)`。非 stripchat 平台返回空 vec（不竞速）。
pub fn hls_cdn_candidates(platform: &str, url: &str) -> Vec<(String, String)> {
    if !platform.eq_ignore_ascii_case("stripchat") {
        return Vec::new();
    }
    rewrite_stripchat(url)
}

/// 拆分出 `(scheme, host, path_with_query)`；scheme/host 缺失返回 None。
fn split_url(url: &str) -> Option<(&str, &str, &str)> {
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    let rest = &url[scheme_end + 3..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..host_end];
    let path = if host_end < rest.len() {
        &rest[host_end..]
    } else {
        "/"
    };
    Some((scheme, host, path))
}

/// 把 path 中 `/hls/{rest}` 或 `/b-hls-{node}/{rest}` 的前缀剥出来。
fn push_unique(
    out: &mut Vec<(String, String)>,
    seen: &mut HashSet<String>,
    tld: &str,
    url: String,
) {
    if seen.insert(url.clone()) {
        out.push((tld.to_string(), url));
    }
}

fn rewrite_stripchat(url: &str) -> Vec<(String, String)> {
    let Some((scheme, host, path)) = split_url(url) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(url.to_string());

    // 形态一：b-hls-{node}.doppiocdn.live/hls/{rest} → media-hls.{tld}/b-hls-{node}/{rest}
    if let Some(node) = host
        .strip_suffix(".doppiocdn.live")
        .and_then(|rest| rest.strip_prefix("b-hls-"))
    {
        let rest = path
            .strip_prefix("/hls/")
            .unwrap_or(path.trim_start_matches('/'));
        for tld in STRIPCHAT_TLDS {
            if *tld == "doppiocdn.live" {
                continue;
            }
            let candidate = format!("{scheme}://media-hls.{tld}/b-hls-{node}/{rest}");
            push_unique(&mut out, &mut seen, tld, candidate);
        }
        return out;
    }

    // 形态二：media-hls.{tld}/b-hls-{node}/{rest} → live 节点域名 + 其它 TLD 同构。
    if let Some(rest) = path.strip_prefix("/b-hls-") {
        let mut parts = rest.splitn(2, '/');
        if let (Some(node), Some(tail)) = (parts.next(), parts.next()) {
            let live = format!("{scheme}://b-hls-{node}.doppiocdn.live/hls/{tail}");
            push_unique(&mut out, &mut seen, "doppiocdn.live", live);
            for tld in STRIPCHAT_TLDS {
                let candidate = format!("{scheme}://media-hls.{tld}/b-hls-{node}/{tail}");
                push_unique(&mut out, &mut seen, tld, candidate);
            }
            return out;
        }
    }

    // 形态三：同构域名（edge-hls.doppiocdn.com 等）只替换 TLD 后缀。
    for tld in STRIPCHAT_TLDS {
        if let Some(prefix) = host.strip_suffix(tld) {
            if !prefix.ends_with('.') {
                continue;
            }
            for target in STRIPCHAT_TLDS {
                if target == tld {
                    continue;
                }
                let candidate = format!("{scheme}://{prefix}{target}{path}");
                push_unique(&mut out, &mut seen, target, candidate);
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_stripchat_has_no_candidates() {
        assert!(hls_cdn_candidates("douyin", "https://cdn.example.com/hls/seg.ts").is_empty());
    }

    #[test]
    fn live_node_rewrites_to_media_tlds() {
        let out = hls_cdn_candidates(
            "stripchat",
            "https://b-hls-12.doppiocdn.live/hls/abc/seg.ts?token=tk",
        );
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://media-hls.doppiocdn.com/b-hls-12/abc/seg.ts?token=tk"));
        assert!(urls.contains(&"https://media-hls.doppiocdn.net/b-hls-12/abc/seg.ts?token=tk"));
        // 不含源 live 域名（那是形态一的目标，不是候选）
        assert!(!urls.iter().any(|u| u.contains(".doppiocdn.live")));
    }

    #[test]
    fn media_tld_rewrites_to_live_and_other_tlds() {
        let out = hls_cdn_candidates(
            "stripchat",
            "https://media-hls.doppiocdn.com/b-hls-7/xyz/seg.ts",
        );
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://b-hls-7.doppiocdn.live/hls/xyz/seg.ts"));
        assert!(urls.contains(&"https://media-hls.doppiocdn.net/b-hls-7/xyz/seg.ts"));
    }

    #[test]
    fn edge_host_rewrites_tld() {
        let out = hls_cdn_candidates(
            "stripchat",
            "https://edge-hls.doppiocdn.com/hls/1/seg.ts?token=tk",
        );
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://edge-hls.doppiocdn.net/hls/1/seg.ts?token=tk"));
    }
}
