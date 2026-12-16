//! 平台行为策略声明（集中收口「平台特例」，避免 `app`/`httpd` 出现平台名）。
//!
//! 这里放的是「录制/探测编排需要知道的平台属性」：
//! - 启动间隔下限（FC2 并发 control WS 上限 → 拉开启动间隔）
//! - 零分片结束的错误语义（FC2 死 token 是自愈型瞬时错误）
//! - 健康检查的额外探测域名（Stripchat 多 TLD 竞速）
//!
//! 新增平台如需同类特例，只改本文件，不改调用方。

/// 探测前需要独占长连接的平台返回的存活守护（Drop 即释放）。
pub struct ProbeKeepalive {
    _inner: crate::adapters::fc2_ws_keepalive::Fc2Keepalive,
}

/// 探测前获取平台独占连接守护；不需要的平台返回 `None`。
pub async fn acquire_probe_guard(
    ctx: &crate::adapter::AdapterCtx,
    url: &str,
) -> Option<ProbeKeepalive> {
    crate::adapters::fc2_ws_keepalive::Fc2Keepalive::acquire_for_url(ctx, url)
        .await
        .map(|inner| ProbeKeepalive { _inner: inner })
}

/// 启动间隔下限：`base_ms` 之外平台额外要求的最小间隔。
pub fn startup_gate_ms(platform: &str, base_ms: i64) -> i64 {
    if platform == "fc2" {
        base_ms.max(crate::adapters::fc2_ws_keepalive::FC2_MIN_START_GAP_MS)
    } else {
        base_ms
    }
}

/// 零分片结束（起录即空）是否属于可自愈的瞬时错误；返回独立错误码。
pub fn zero_fragment_transient_code(platform: &str) -> Option<&'static str> {
    (platform == "fc2").then_some("fc2.dead_token")
}

/// 平台专属的健康检查额外目标：`(label, url, leg)`。
pub fn extra_health_targets(platform: &str) -> Vec<(String, String, &'static str)> {
    let mut out = Vec::new();
    if platform == "stripchat" {
        for tld in crate::adapters::stripchat::CDN_TLDS {
            out.push((
                format!("CDN · {tld}"),
                format!("https://edge-hls.{tld}/"),
                "cdn",
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fc2_has_special_start_gate_and_transient_zero() {
        assert!(startup_gate_ms("fc2", 3_000) >= 3_000);
        assert_eq!(startup_gate_ms("stripchat", 3_000), 3_000);
        assert_eq!(zero_fragment_transient_code("fc2"), Some("fc2.dead_token"));
        assert_eq!(zero_fragment_transient_code("stripchat"), None);
    }

    #[test]
    fn stripchat_has_extra_health_targets() {
        assert!(!extra_health_targets("stripchat").is_empty());
        assert!(extra_health_targets("fc2").is_empty());
    }
}
