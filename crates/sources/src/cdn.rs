//! 分片 CDN 候选生成（对齐 girlscam `sources/src/cdn.rs::hls_cdn_candidates`）。
//!
//! stripchat 的分片分布在多个 doppiocdn TLD 上，同一分片在每条 TLD 的路径形态不同
//! （`b-hls-{node}.doppiocdn.live/hls/{rest}` ↔ `media-hls.{tld}/b-hls-{node}/{rest}`）。
//! 主分片一旦在源地址失败，就按本函数给出的候选跨 TLD 并发竞速兜底，
//! 避免「源节点抖动就整段录不下去」。
//!
//! # 为什么按 host 判定，而不是按平台名
//!
//! 早先入口是 `hls_cdn_candidates(platform, url)`，靠 `platform == "stripchat"`
//! 分支；平台名于是从装配层一路经 `with_cdn` / `with_platform` 下沉进
//! `capture` 的清单源与分片下载器，通用录制层从此认识平台名（06§3 B-4 红线）。
//!
//! 真正决定「这条 URL 能不能跨 TLD 改写」的是 **host 属于哪个 CDN 族**，不是
//! 平台标签：同一条 doppiocdn URL 由谁产出并不影响改写规则，而 stripchat 哪天
//! 换了 CDN，平台名判据就会误伤。所以入口改为 [`cdn_candidates_for`]，只吃
//! URL；`capture` 通过 [`CdnCandidateFn`] 拿到这个纯函数，不再持有平台名。
//!
//! 本函数**纯字符串改写**（不引 `url` crate）：识别 scheme://host/path 三段再按形态改写。

use std::collections::HashSet;

/// 全项目唯一的 URL 拆分实现（C5，见 [`vigilrec_net::split_url`]）。
use vigilrec_net::split_url;

/// stripchat 分片可能出现的全部 CDN TLD。
pub const STRIPCHAT_TLDS: &[&str] = &[
    "doppiocdn.com",
    "doppiocdn.media",
    "doppiocdn.net",
    "doppiocdn.org",
    "doppiocdn.live",
];

/// 候选生成器签名（形状在 `contract::streams`，这里保留历史路径）。
///
/// `capture` 只持这个 trait object，装配层注入
/// `Arc::new(vigilrec_sources::cdn::cdn_candidates_for)`。返回空 vec 表示
/// 「这条 URL 没有跨 TLD 候选」，走单腿路径。
pub use vigilrec_contract::CdnCandidateFn;

/// 生成一条 URL 的跨 TLD 候选（**不含源 URL 本身**）。
///
/// 当前只认 `doppiocdn.*` 族（stripchat）；其它 host 返回空 vec（不竞速）。
/// 平台名不参与判定——见模块注释。
pub fn cdn_candidates_for(url: &str) -> Vec<(String, String)> {
    let Some((_, host, _)) = split_url(url) else {
        return Vec::new();
    };
    if !STRIPCHAT_TLDS.iter().any(|tld| host.contains(tld)) {
        return Vec::new();
    }
    rewrite_stripchat(url)
}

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
    use std::sync::Arc;

    #[test]
    fn non_doppiocdn_has_no_candidates() {
        assert!(cdn_candidates_for("https://cdn.example.com/hls/seg.ts").is_empty());
    }

    #[test]
    fn live_node_rewrites_to_media_tlds() {
        let out = cdn_candidates_for("https://b-hls-12.doppiocdn.live/hls/abc/seg.ts?token=tk");
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://media-hls.doppiocdn.com/b-hls-12/abc/seg.ts?token=tk"));
        assert!(urls.contains(&"https://media-hls.doppiocdn.net/b-hls-12/abc/seg.ts?token=tk"));
        // 不含源 live 域名（那是形态一的目标，不是候选）
        assert!(!urls.iter().any(|u| u.contains(".doppiocdn.live")));
    }

    #[test]
    fn media_tld_rewrites_to_live_and_other_tlds() {
        let out = cdn_candidates_for("https://media-hls.doppiocdn.com/b-hls-7/xyz/seg.ts");
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://b-hls-7.doppiocdn.live/hls/xyz/seg.ts"));
        assert!(urls.contains(&"https://media-hls.doppiocdn.net/b-hls-7/xyz/seg.ts"));
    }

    #[test]
    fn edge_host_rewrites_tld() {
        let out = cdn_candidates_for("https://edge-hls.doppiocdn.com/hls/1/seg.ts?token=tk");
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert!(urls.contains(&"https://edge-hls.doppiocdn.net/hls/1/seg.ts?token=tk"));
    }

    #[test]
    fn candidate_fn_alias_works() {
        let f: CdnCandidateFn = Arc::new(cdn_candidates_for);
        assert!(!f("https://b-hls-1.doppiocdn.live/hls/a/seg.ts").is_empty());
        assert!(f("https://cdn.example.com/hls/seg.ts").is_empty());
    }
}
