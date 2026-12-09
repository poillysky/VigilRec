//! HTML 实体反转义（C8）。
//!
//! 平台返回的标题/昵称常带 `&amp;` `&#39;` 这类实体（FC2 尤其多）。
//! 规则：只解命名实体与十进制/十六进制数字实体；未知实体原样保留；
//! `&` 后 10 字符内没有 `;` 视为普通 `&`，避免把长文本当实体吞掉。

/// 反转义 HTML 实体。
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" | "#39" => out.push('\''),
            "nbsp" => out.push(' '),
            _ => {
                if let Some(num) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .filter(|n| *n <= 0x10FFFF)
                    .and_then(char::from_u32)
                {
                    out.push(num);
                } else if let Some(num) = entity
                    .strip_prefix('#')
                    .and_then(|d| d.parse::<u32>().ok())
                    .filter(|n| *n <= 0x10FFFF)
                    .and_then(char::from_u32)
                {
                    out.push(num);
                } else {
                    out.push_str(&tail[..=end]);
                }
            }
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_named_and_numeric() {
        assert_eq!(unescape("A &amp; B"), "A & B");
        assert_eq!(unescape("it&#39;s"), "it's");
        assert_eq!(unescape("it&#x27;s"), "it's");
        assert_eq!(unescape("a&nbsp;b"), "a b");
    }

    #[test]
    fn keeps_unknown_and_bare_ampersand() {
        assert_eq!(unescape("&unknown;"), "&unknown;");
        assert_eq!(unescape("Tom & Jerry"), "Tom & Jerry");
        assert_eq!(unescape("a & b; c"), "a & b; c");
    }
}
