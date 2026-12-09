//! Cookie 串取单个字段（C10）。
//!
//! 用户在配置里粘贴的「Cookie」形态千奇百怪：裸值、`Cookie: k=v` 前缀、
//! 整段分号串、甚至是把 `{"k":"v"}` 的 JSON 复制进来。每个适配器都各写一遍
//! 「剥前缀 → 试 JSON → 试分号串 → 当裸值」既啰嗦又容易漏分支。
//!
//! 这里只做**取字段**这一件事：返回指定字段的值，其余 Cookie 一律丢弃——
//! 把 `_ga`/`tid`/`deviceId` 之类无关 Cookie 带到 API 或 CDN 只会增加指纹面。

/// 从用户粘贴的 Cookie 串里取字段 `name` 的值。
///
/// 依次尝试：
/// 1. 剥掉可选的 `Cookie:` / `cookie:` 前缀并 trim；
/// 2. 以 `{` 开头 → 按 JSON 对象取 `name` 字段；
/// 3. 含 `=` → 按 `;` 切分后取 `name=` 的值；
/// 4. 其余（不含 `=`、不含 `{`）→ 视为 `name` 的裸值。
///
/// 空串、空值、字段缺失均返回 `None`。
pub fn field(raw: &str, name: &str) -> Option<String> {
    let mut v = raw.trim();
    if let Some(rest) = v
        .strip_prefix("Cookie:")
        .or_else(|| v.strip_prefix("cookie:"))
    {
        v = rest.trim();
    }
    if v.is_empty() {
        return None;
    }
    if v.starts_with('{') {
        let json: serde_json::Value = serde_json::from_str(v).ok()?;
        let val = json.get(name).and_then(|x| x.as_str())?.trim();
        return (!val.is_empty()).then(|| val.to_string());
    }
    if v.contains('=') {
        for part in v.split(';') {
            let Some((k, val)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                let val = val.trim();
                return (!val.is_empty()).then(|| val.to_string());
            }
        }
        return None;
    }
    (!v.is_empty()).then(|| v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_all_pasted_forms() {
        assert_eq!(field("abc", "uniqid"), Some("abc".into()));
        assert_eq!(field("uniqid=abc", "uniqid"), Some("abc".into()));
        assert_eq!(field("Cookie: uniqid=abc", "uniqid"), Some("abc".into()));
        assert_eq!(field(r#"{"uniqid":"abc"}"#, "uniqid"), Some("abc".into()));
    }

    #[test]
    fn keeps_only_named_field() {
        assert_eq!(
            field("_ga=1; uniqid=abc; tid=xyz; deviceId=web_1", "uniqid"),
            Some("abc".into())
        );
        assert_eq!(field("_ga=1; tid=xyz", "uniqid"), None);
    }

    #[test]
    fn rejects_empty() {
        assert_eq!(field("   ", "uniqid"), None);
        assert_eq!(field("uniqid=", "uniqid"), None);
    }
}
