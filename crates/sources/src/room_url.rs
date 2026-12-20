//! 房间地址归一化与平台归属规则（唯一模块，L1 平台规则层）。
//!
//! 控制面（`httpd`）只做 HTTP 映射，不再判断平台名：
//! - [`validate_url`]：http/https 链接规范化；
//! - [`normalize_room_url`]：按平台规则归一（裸 ID / 自定义 scheme 原样保留，generic 强制真链接）；
//! - [`detect_platform`]：按适配器注册表识别平台（未识别回落 generic）；
//! - [`resolve_create_platform`]：Q2 归属规则——完整 URL 自动识别优先，显式平台兜底裸 ID。

/// 未识别平台时的统一回落 id。
pub const GENERIC_PLATFORM: &str = "generic";

/// 校验并补全 http/https 地址。
pub fn validate_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("直播间 URL 不能为空".into());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).map_err(|e| format!("URL 解析失败：{e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("只支持 http/https 直播间地址".into());
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err("URL 缺少主机名".into());
    }
    Ok(with_scheme)
}

/// 把用户输入的「房间地址」规范成可落库的规范串。
pub fn normalize_room_url(platform: &str, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("直播间 URL 不能为空".into());
    }
    let has_custom_scheme = trimmed
        .split_once("://")
        .map(|(s, _)| !s.is_empty() && s != "http" && s != "https")
        .unwrap_or(false);
    let looks_like_http = {
        let t = trimmed.to_ascii_lowercase();
        if t.starts_with("http://") || t.starts_with("https://") {
            true
        } else if has_custom_scheme {
            false
        } else {
            // 省略 scheme 的链接必须带路径段（`live.douyin.com/123`）才算 URL；
            // 纯裸 ID 可能自带 `.`（抖音号尾点 `xiaoxiaorichang.`、`王富贵儿商贸.`），
            // 不能因为带点就补 `https://` 当 host，否则会存成解析不出的非法 URL。
            t.contains('.') && t.contains('/') && {
                let with_scheme = format!("https://{trimmed}");
                matches!(
                    url::Url::parse(&with_scheme)
                        .ok()
                        .map(|u| u.scheme().to_string())
                        .as_deref(),
                    Some("http") | Some("https")
                )
            }
        }
    };

    if platform.trim().eq_ignore_ascii_case(GENERIC_PLATFORM) {
        let t = trimmed.to_ascii_lowercase();
        let plausible = t.starts_with("http://") || t.starts_with("https://") || t.contains('.');
        if !plausible {
            return Err("通用直链需填写完整 http/https 地址".into());
        }
        return validate_url(trimmed);
    }
    if has_custom_scheme || !looks_like_http {
        return Ok(trimmed.to_string());
    }
    validate_url(trimmed)
}

/// 按 URL 推断平台（未识别返回 `generic`）。
pub fn detect_platform(url: &str) -> String {
    let registry = crate::registry::AdapterRegistry::builtin();
    registry
        .detect(url)
        .map(|a| a.name().to_string())
        .unwrap_or_else(|| GENERIC_PLATFORM.to_string())
}

/// 新建房间的平台归属（Q2 统一规则）。
pub fn resolve_create_platform(explicit: Option<&str>, raw_url: &str) -> String {
    let explicit = explicit
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let trimmed = raw_url.trim();
    let full_url = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    if full_url {
        let detected = detect_platform(trimmed);
        if detected != GENERIC_PLATFORM {
            return detected;
        }
        return explicit.unwrap_or(detected);
    }
    explicit.unwrap_or_else(|| detect_platform(trimmed))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn normalize_accepts_bare_ids_and_string_forms() {
        assert_eq!(
            normalize_room_url("douyin", "60829777").unwrap(),
            "60829777"
        );
        assert_eq!(normalize_room_url("stripchat", "alice").unwrap(), "alice");
        assert_eq!(
            normalize_room_url("baoyu", "449/12345").unwrap(),
            "449/12345"
        );
        assert_eq!(
            normalize_room_url("douyin", "live.douyin.com/123").unwrap(),
            "https://live.douyin.com/123"
        );
        // 裸抖音号可带尾点（中文名/英文 ID），不能被误补成 https URL。
        assert_eq!(
            normalize_room_url("douyin", "xiaoxiaorichang.").unwrap(),
            "xiaoxiaorichang."
        );
        assert_eq!(
            normalize_room_url("douyin", "王富贵儿商贸.").unwrap(),
            "王富贵儿商贸."
        );
        assert!(normalize_room_url("generic", "60829777").is_err());
        assert_eq!(
            normalize_room_url("generic", "https://example.com/x.m3u8").unwrap(),
            "https://example.com/x.m3u8"
        );
    }

    #[test]
    fn create_platform_prefers_detected_full_url() {
        assert_eq!(
            resolve_create_platform(Some("douyin"), "https://stripchat.com/alice"),
            "stripchat"
        );
        assert_eq!(
            resolve_create_platform(Some("douyin"), "60829777"),
            "douyin"
        );
        assert_eq!(detect_platform("https://nope.invalid/x"), "generic");
    }
}
