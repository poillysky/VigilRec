//! 平台连通性自检：列出「这个平台要连通哪些域名」。
//!
//! 与房间探测（`probe`）的分工：房间探测回答「这个主播现在在播吗、流地址是什么」，
//! 需要具体房间号；本模块回答的是**更前置的问题**——「这台机器能不能连上这个平台」。
//!
//! 为什么必须分开：平台连不上时，房间探测报的是 `SourceError::Network` 或
//! `Upstream`，看不出到底是域名被墙、代理出口不对、还是平台自己挂了。把域名
//! 逐个列出来单独打一遍，失败点立刻收敛到某一条腿 / 某一个域名上。
//!
//! 域名清单分两类，混在一起会误导排查方向：
//! - **入口域名**（`api` 腿）：取详情、登录、拿播放地址都打这里，被墙就整平台不可用；
//! - **CDN 域名**（`cdn` 腿）：真正拉分片的地方。入口通、CDN 不通是最常见的
//!   「能探测到开播但录不下来」，只测入口会漏掉。

use vigilrec_config::PlatformConfig;

/// 一条待探测的域名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    /// 展示名（「入口域名」「CDN · doppiocdn.com」）。
    pub label: String,
    /// 打哪个 URL（已带 scheme）。
    pub url: String,
    /// 走哪条腿：`api` / `cdn`。CDN 与入口常常允许不同代理（07§4.1）。
    pub leg: &'static str,
}

/// 出厂入口域名（矩阵 `host` 字段的默认值，也是这里留空时的回落值）。
///
/// 与能力矩阵里的 `default` 必须一致：矩阵给前端显示「留空用这个」，这里
/// 真正拿它去发请求——两处漂移会让用户看到 `live.douyin.com` 而实际打的是
/// 另一个域名。由 [`hosts_match_matrix_defaults`] 守着。
fn default_host(platform: &str) -> Option<&'static str> {
    match platform {
        "douyin" => Some(crate::adapters::douyin::HOST_DEFAULT),
        "stripchat" => Some(crate::adapters::stripchat::HOST_DEFAULT),
        "baoyu" => Some(crate::adapters::baoyu::HOST_DEFAULT),
        "bigo" => Some(crate::adapters::bigo::HOST_DEFAULT),
        "chaturbate" => Some(crate::adapters::chaturbate::HOST_DEFAULT),
        "cam4" => Some(crate::adapters::cam4::HOST_DEFAULT),
        "camsoda" => Some(crate::adapters::camsoda::HOST_DEFAULT),
        "amateurtv" => Some(crate::adapters::amateurtv::HOST_DEFAULT),
        "pandatv" => Some(crate::adapters::pandatv::HOST_DEFAULT),
        _ => None,
    }
}

/// 取当前生效的入口域名（配置优先，留空回落出厂值）。
fn entry_host(platform: &str, pc: Option<&PlatformConfig>) -> Option<String> {
    let configured = pc
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string());
    configured.or_else(|| default_host(platform).map(|s| s.to_string()))
}

/// 列出该平台需要探测的域名。
///
/// 无入口域名的平台（`generic` 直链、`agora` 走 WebRTC 信令）返回空表——
/// 它们没有「平台域名」这个概念，前端据此显示「该平台无固定域名」而不是
/// 报一个假的失败。
pub fn probe_targets(platform: &str, pc: Option<&PlatformConfig>) -> Vec<ProbeTarget> {
    let mut out = Vec::new();
    if let Some(host) = entry_host(platform, pc) {
        out.push(ProbeTarget {
            label: "入口域名".into(),
            url: format!("{host}/"),
            leg: "api",
        });
    }
    // CDN 域名只有 stripchat 有固定集合（多 TLD 竞速）；别的平台 CDN 主机
    // 是从播放地址里现取的，配置期无从枚举。
    if platform == "stripchat" {
        for tld in crate::adapters::stripchat::CDN_TLDS {
            out.push(ProbeTarget {
                label: format!("CDN · {tld}"),
                url: format!("https://edge-hls.{tld}/"),
                leg: "cdn",
            });
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn pc_with_host(host: &str) -> PlatformConfig {
        PlatformConfig {
            extra: [("host".to_string(), host.to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn douyin_has_one_entry_target() {
        let t = probe_targets("douyin", None);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].label, "入口域名");
        assert_eq!(t[0].url, "https://live.douyin.com/");
        assert_eq!(t[0].leg, "api");
    }

    #[test]
    fn stripchat_lists_entry_plus_every_cdn_tld() {
        let t = probe_targets("stripchat", None);
        assert_eq!(t.len(), 1 + crate::adapters::stripchat::CDN_TLDS.len());
        assert_eq!(t[0].leg, "api");
        assert!(t[1..].iter().all(|x| x.leg == "cdn"));
        assert!(t[1].url.starts_with("https://edge-hls."));
    }

    #[test]
    fn configured_host_overrides_default() {
        let pc = pc_with_host("https://mirror.example.com/");
        let t = probe_targets("douyin", Some(&pc));
        assert_eq!(t[0].url, "https://mirror.example.com/");
    }

    #[test]
    fn blank_host_falls_back_to_default() {
        let pc = pc_with_host("   ");
        let t = probe_targets("douyin", Some(&pc));
        assert_eq!(t[0].url, "https://live.douyin.com/");
    }

    #[test]
    fn platforms_without_host_yield_no_targets() {
        assert!(probe_targets("generic", None).is_empty());
        assert!(probe_targets("agora", None).is_empty());
        assert!(probe_targets("ghost", None).is_empty());
    }

    /// 矩阵里 `host` 字段的默认值必须与这里真正发请求用的默认值一致。
    ///
    /// 漂移后果：弹窗显示「留空使用 https://live.douyin.com」，而实际探测打的
    /// 是另一个域名，用户按提示排查永远对不上。
    #[test]
    fn hosts_match_matrix_defaults() {
        for (id, want) in [
            ("douyin", crate::adapters::douyin::HOST_DEFAULT),
            ("stripchat", crate::adapters::stripchat::HOST_DEFAULT),
            ("baoyu", crate::adapters::baoyu::HOST_DEFAULT),
            ("bigo", crate::adapters::bigo::HOST_DEFAULT),
            ("chaturbate", crate::adapters::chaturbate::HOST_DEFAULT),
            ("cam4", crate::adapters::cam4::HOST_DEFAULT),
            ("camsoda", crate::adapters::camsoda::HOST_DEFAULT),
            ("amateurtv", crate::adapters::amateurtv::HOST_DEFAULT),
            ("pandatv", crate::adapters::pandatv::HOST_DEFAULT),
        ] {
            let cap = crate::capability::find(id).unwrap();
            let field = cap
                .fields
                .iter()
                .find(|f| f.key == "host")
                .unwrap_or_else(|| panic!("{id} 的矩阵缺少 host 字段"));
            assert_eq!(field.default, want, "{id} 的 host 默认值与 health 不一致");
        }
    }
}
