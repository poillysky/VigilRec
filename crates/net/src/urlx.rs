//! URL 拆分的唯一实现（C5）。
//!
//! 「把 URL 拆成 scheme / host / path」这件事在 `sources::cdn`（分片改写）与
//! `net::cdn`（多 TLD 竞速）里各写过一遍，判定细节一旦分叉，同一条 URL 在
//! 适配器和网络层会得到不同的 host，改写到不存在的域名上。
//!
//! 这里只做**纯字符串**拆分（不引 `url` crate、不做百分号解码、不校验合法性）：
//! 调用方都是拿已从 JSON/清单里取出的绝对 URL，只需要定位三段边界。
//! 需要严格校验的地方（用户输入）不走这里。

/// 拆出 `(scheme, host, path_with_query)`。
///
/// - `path` 缺失时补 `"/"`，调用方拼接不必再判空；
/// - 无 `://` 或 host 为空返回 `None`。
pub fn split_url(url: &str) -> Option<(&str, &str, &str)> {
    let url = url.trim();
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    let rest = &url[scheme_end + 3..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..host_end];
    if scheme.is_empty() || host.is_empty() {
        return None;
    }
    let path = if host_end < rest.len() {
        &rest[host_end..]
    } else {
        "/"
    };
    Some((scheme, host, path))
}

/// 只取 host（忽略 scheme、userinfo、端口、大小写原样）。
///
/// 与 [`split_url`] 的差别：这里把 `?` / `#` 也算作 host 边界，
/// 因此 `https://bigo.tv?id=1` 这类**无路径但有查询**的 URL 也能取对 host。
pub fn host_of(url: &str) -> Option<&str> {
    let s = url.trim();
    let after_scheme = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = hostport.split(':').next().unwrap_or(hostport);
    (!host.is_empty()).then_some(host)
}

/// RFC 3986 百分号编码：unreserved 集 `A-Za-z0-9-_.~` 原样，其余按 `%XX` 大写。
///
/// 空格编码为 `%20`（不是 `+`）——查询串拼参、签名串都用这一种；
/// 表单体要 `+` 用 [`form_encode`]。
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `application/x-www-form-urlencoded` 编码（空格按 `+`，对齐 Go `url.Values.Encode`）。
pub fn form_encode(params: &[(&str, &str)]) -> Vec<u8> {
    let mut out = String::new();
    for (i, (k, v)) in params.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        push_form_component(&mut out, k);
        out.push('=');
        push_form_component(&mut out, v);
    }
    out.into_bytes()
}

fn push_form_component(out: &mut String, s: &str) {
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_full_url() {
        assert_eq!(
            split_url("https://b-hls-12.doppiocdn.live/hls/a/seg.ts?t=1"),
            Some(("https", "b-hls-12.doppiocdn.live", "/hls/a/seg.ts?t=1"))
        );
    }

    #[test]
    fn missing_path_becomes_slash() {
        assert_eq!(
            split_url("https://example.com"),
            Some(("https", "example.com", "/"))
        );
    }

    #[test]
    fn rejects_relative_and_empty_host() {
        assert_eq!(split_url("/just/a/path"), None);
        assert_eq!(split_url("https:///nohost"), None);
        assert_eq!(split_url(""), None);
    }

    #[test]
    fn trims_surrounding_whitespace() {
        assert_eq!(
            split_url("  https://example.com/a  "),
            Some(("https", "example.com", "/a"))
        );
    }

    #[test]
    fn host_helper_agrees() {
        let u = "https://media-hls.doppiocdn.net/b-hls-7/x/seg.ts";
        assert_eq!(host_of(u), Some("media-hls.doppiocdn.net"));
    }

    #[test]
    fn percent_encodes_unreserved_and_space() {
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(percent_encode("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn form_encodes_like_go() {
        let body = form_encode(&[("client_version", "2.2.1 [1]"), ("ipv6", "")]);
        assert_eq!(
            String::from_utf8(body).expect("utf8"),
            "client_version=2.2.1+%5B1%5D&ipv6="
        );
    }
}
