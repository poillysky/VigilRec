//! 安全横切原语（对齐 `docs/2-分层设计/17-横切基础设施.md` §10）。
//!
//! 这里的每个函数都对应一条「漏了就会出事、而且事后查不出来」的规则：
//!
//! - 凭据进日志：日志文件会被打包发给别人排查问题，一次 `{:?}` 就是永久泄露。
//! - 磁盘文件权限：Linux 上 `File::create` 默认 0644，同机其它用户能读 `config.yml`。
//! - 出站 scheme：`file://` 交给 HTTP 客户端去 open 就是任意文件读取。
//! - 路径穿越：`../` 拼接在几十个调用点各写一遍，总有一处漏。
//! - 代理凭证：`http://user:pass@proxy` 里的密码会原样进 `tracing::debug!`。
//!
//! 所以这些判定集中在一个模块里，**其它地方只允许调用这里**，不允许自己写
//! `starts_with("http")` 这种近似判断。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 脱敏占位符（与 `mask::MASK` 同一字面量，前端据此识别「未改」）。
pub const REDACTED: &str = "***";

/// 允许的出站 scheme（**默认拒绝，白名单只有这两条**）。
pub const ALLOWED_SCHEMES: [&str; 2] = ["http", "https"];

/// 日志里对敏感键的识别词（小写包含匹配）。
pub const SENSITIVE_KEY_HINTS: [&str; 12] = [
    "password",
    "passwd",
    "secret",
    "token",
    "cookie",
    "authorization",
    "auth",
    "credential",
    "apikey",
    "api_key",
    "private",
    "session_key",
];

/// 敏感值的形态识别（用于「键名不像但值明显是凭据」的场景）。
pub const SENSITIVE_VALUE_PREFIXES: [&str; 5] = ["bearer ", "basic ", "token ", "cookie ", "sk-"];

/// 配置文件权限：只给属主读写执行（0600 是文件，目录用 0700）。
pub const FILE_MODE_SECRET: u32 = 0o600;
/// 目录权限（含配置与录制产物的私有目录）。
pub const DIR_MODE_PRIVATE: u32 = 0o700;

/// 凭据校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityError {
    /// scheme 不在白名单。
    BadScheme { scheme: String },
    /// 缺 host（`http:///path` 这类）。
    MissingHost,
    /// 路径穿越。
    PathEscape { requested: String },
    /// 凭据出现在不该出现的位置（日志/事件/文档）。
    CredentialLeak { where_: &'static str },
    /// 数值超出允许区间。
    OutOfRange { field: &'static str, value: i64 },
}

impl SecurityError {
    pub fn code(&self) -> &'static str {
        match self {
            SecurityError::BadScheme { .. } => "security.bad_scheme",
            SecurityError::MissingHost => "security.missing_host",
            SecurityError::PathEscape { .. } => "security.path_escape",
            SecurityError::CredentialLeak { .. } => "security.credential_leak",
            SecurityError::OutOfRange { .. } => "security.out_of_range",
        }
    }

    pub fn message(&self) -> String {
        match self {
            SecurityError::BadScheme { scheme } => {
                format!("不支持的协议 {scheme}，只允许 http/https")
            }
            SecurityError::MissingHost => "URL 缺少主机名".to_string(),
            SecurityError::PathEscape { requested } => {
                format!("路径越界：{requested}")
            }
            SecurityError::CredentialLeak { where_ } => {
                format!("{where_} 中检测到凭据，已拒绝")
            }
            SecurityError::OutOfRange { field, value } => {
                format!("{field} 的值 {value} 超出允许范围")
            }
        }
    }
}

impl std::fmt::Display for SecurityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for SecurityError {}

/// 提取 URL 的 scheme（小写；无 `:` 或 `:` 前含 `/` 视为无 scheme）。
///
/// **不引 `url` crate**：`config` 是最底层，`url` 会带进 idna/icu 一大串依赖，
/// 而这里只需要「scheme + host」两个判断。
pub fn scheme_of(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let idx = raw.find(':')?;
    let head = &raw[..idx];
    if head.is_empty() || head.contains('/') || head.contains('?') || head.contains('#') {
        return None;
    }
    // RFC 3986：scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )
    let mut chars = head.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.') {
        return None;
    }
    Some(head.to_ascii_lowercase())
}

/// 提取 URL 的 authority（`//` 之后到 `/?#` 之前），去掉 userinfo。
pub fn host_of(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let after = raw.split_once("//").map(|(_, rest)| rest)?;
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.is_empty() {
        return None;
    }
    Some(host.to_string())
}

/// 校验出站 URL：**只允许 http/https 且必须有 host**。
///
/// `file://`、`gopher://`、`data:` 一律拒绝——把用户可控的 URL 交给 HTTP 客户端
/// 时，`file://` 就是任意文件读取，`gopher://` 就是 SSRF 打内网。
pub fn validate_outbound_url(raw: &str) -> Result<String, SecurityError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SecurityError::MissingHost);
    }
    let scheme = scheme_of(trimmed).ok_or(SecurityError::MissingHost)?;
    if !ALLOWED_SCHEMES.contains(&scheme.as_str()) {
        return Err(SecurityError::BadScheme { scheme });
    }
    if host_of(trimmed).is_none() {
        return Err(SecurityError::MissingHost);
    }
    Ok(trimmed.to_string())
}

/// 判断是否允许的出站 scheme（供已有 URL 的快速筛查）。
pub fn is_allowed_scheme(raw: &str) -> bool {
    scheme_of(raw).is_some_and(|s| ALLOWED_SCHEMES.contains(&s.as_str()))
}

/// 剥掉 URL 里的 userinfo（`http://u:p@h/x` → `http://h/x`）。
///
/// 日志、事件、错误详情都必须用这个函数处理过的 URL：代理地址与部分平台
/// 的拉流地址把凭据写在 userinfo 里。
pub fn strip_userinfo(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((head, rest)) = trimmed.split_once("//") else {
        return trimmed.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{head}//{host}{}", &rest[end..]),
        None => trimmed.to_string(),
    }
}

/// 日志用 URL 脱敏：在 [`strip_userinfo`] 之上再把 query 整段抹掉。
///
/// 签名 URL 的 token 常放在 query（`?sign=...&expire=...`），只剥 userinfo
/// 仍会把它写进日志/告警。保留 scheme/host/path 便于定位。
pub fn redact_url(raw: &str) -> String {
    let s = strip_userinfo(raw);
    match s.split_once('?') {
        Some((head, _)) => format!("{head}?…"),
        None => s,
    }
}

/// 从 URL 的 userinfo 里取出密码（用于「代理凭证单独加密」的迁移路径）。
pub fn userinfo_password(raw: &str) -> Option<String> {
    let (_, rest) = raw.trim().split_once("//")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let (userinfo, _) = authority.rsplit_once('@')?;
    let (_, pass) = userinfo.split_once(':')?;
    if pass.is_empty() {
        None
    } else {
        Some(pass.to_string())
    }
}

/// 键名是否敏感（日志脱敏用）。
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_HINTS.iter().any(|h| lower.contains(h))
}

/// 值形态是否像凭据（键名不像时的兜底）。
pub fn looks_like_secret(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if SENSITIVE_VALUE_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return true;
    }
    // 长且字符集像 base64/hex 的串（32 位以上连续 [A-Za-z0-9+/=_-]）。
    let compact: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(*c))
        .collect();
    compact.len() >= 32 && compact.len() == lower.len()
}

/// 脱敏一个**日志字段**：字段名敏感就整段打码，否则把值里的键值对与 URL 凭据摘掉。
///
/// 为什么不能只按字段名判：`tracing::warn!(url = %u, "…")` 的字段名是 `url`，
/// 而凭据在值里（`http://user:pass@host`）；反过来 `tracing::warn!("password={p}")`
/// 把凭据塞进了 `message`。两条路都得堵，所以名字与值各判一次。
pub fn redact_value(name: &str, rendered: &str) -> String {
    if is_sensitive_key(name) {
        return REDACTED.to_string();
    }
    redact_userinfo(&redact_line(rendered))
}

/// 整段文本脱敏：先按键值对脱敏，再摘 URL 里的凭据。
///
/// 顺序不能反：`redact_line` 处理 `password=xxx`，`redact_userinfo` 处理
/// `url=http://user:pass@host` 这种「值本身是 URL」的形态，两者互补。
pub fn redact_text(text: &str) -> String {
    redact_userinfo(&redact_line(text))
}

/// JSON 日志行的固定结构字段：不是凭据，保留原值避免破坏语义/格式。
const JSON_SAFE_KEYS: &[&str] = &["timestamp", "level", "target", "filename", "line_number"];

/// 单条日志里字符串值的最大展示长度（字符）。
///
/// 原始报文（`join 响应` / `raw`）、ffmpeg stderr、长 URL 错误串动辄几 KB，
/// 一行日志变成大段文章既难读又挤爆采集器；日志层统一把值压平换行并截断，
/// 超过部分用 `…(+N字)` 标明，完整原文仍需排查时从源码/上游复现。
pub const MAX_LOG_FIELD_CHARS: usize = 240;

/// 把日志值里的换行/制表符压成空格并合并连续空白，保证单条日志不分段。
fn flatten_log_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// 按字符数截断日志值，保留开头并标注省略字数。
fn truncate_log_value(input: &str, max_chars: usize) -> String {
    let total = input.chars().count();
    if total <= max_chars {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max_chars).collect();
    out.push_str(&format!("…(+{}字)", total - max_chars));
    out
}

/// 日志字符串值的统一压缩：脱敏后的值先压平换行与连续空白，再按 [`MAX_LOG_FIELD_CHARS`] 截断。
pub fn compact_log_value(input: &str) -> String {
    truncate_log_value(&flatten_log_whitespace(input), MAX_LOG_FIELD_CHARS)
}

/// 控制台日志整段字段文本压缩：压平换行/连续空白并按 `max_chars` 截断，避免一条日志变成长段落。
pub fn compact_log_text(input: &str, max_chars: usize) -> String {
    truncate_log_value(&flatten_log_whitespace(input), max_chars)
}

/// 按 JSON 结构递归脱敏：敏感键整项替换为字符串 `"***"`，字符串值过文本脱敏并压缩长度。
///
/// 为什么不能直接用 [`redact_line`] 处理整行 JSON：它按文本把敏感键后面的
/// token 替换为裸 `***`，遇到数字（如 `set_cookie_headers: 3`）或数组会产出
/// `"key":***` 这种非法 JSON，整行日志无法解析。结构化替换保证输出仍是合法 JSON。
fn redact_json_value(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_sensitive_key(key) {
                    if matches!(val, serde_json::Value::String(s) if s.is_empty()) {
                        continue;
                    }
                    *val = serde_json::Value::String(REDACTED.to_string());
                } else if !JSON_SAFE_KEYS.contains(&key.as_str()) {
                    redact_json_value(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(s) => {
            let clean = compact_log_value(&redact_text(s));
            if clean != *s {
                *s = clean;
            }
        }
        _ => {}
    }
}

/// 尝试把一行 JSON 日志结构化脱敏；非 JSON 行返回 `None` 交调用方走文本脱敏。
///
/// 保留行尾换行符；解析失败（非 JSON/被截断）也返回 `None`，不会丢日志。
pub fn redact_json_line(line: &str) -> Option<String> {
    let has_newline = line.ends_with('\n');
    let body = line.strip_suffix('\n').unwrap_or(line);
    let trimmed = body.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return None;
    }
    let mut v: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    redact_json_value(&mut v);
    let mut out = serde_json::to_string(&v).ok()?;
    if has_newline {
        out.push('\n');
    }
    Some(out)
}

/// 把文本里所有 URL 的 userinfo 段替换成 `***`，保留 scheme 与主机。
///
/// 与 [`redact_line`] 的分工：`redact_line` 只认 `key=value` 形态，认不出
/// 「整段就是一个 URL」的值；这里按 `://` 定位 authority 段再找 `@`。
pub fn redact_userinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            out.push_str("://");
            let start = i + 3;
            let mut j = start;
            // authority 段到路径/查询/片段/空白/引号为止。
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b' ' | b'\t'
                        | b'"'
                        | b'\''
                        | b'/'
                        | b'?'
                        | b'#'
                        | b','
                        | b')'
                        | b']'
                        | b'}'
                        | 0x1b
                )
            {
                j += 1;
            }
            let authority = &text[start..j];
            match authority.rsplit_once('@') {
                Some((_, host)) => {
                    out.push_str(REDACTED);
                    out.push('@');
                    out.push_str(host);
                }
                None => out.push_str(authority),
            }
            i = j;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 把 `key=value` / `key: value` 形态的一行日志脱敏。
///
/// 只处理**明确是键值对**的形态；自由文本不做启发式替换——把正常日志里的
/// 长数字串打成 `***` 会让日志彻底不可读。
///
/// 会整段透传 ANSI 转义序列：控制台 layer 用颜色把键名与等号包起来
/// （`\x1b[3mpassword\x1b[0m=`），不跳过颜色码就认不出键名，脱敏静默失效。
pub fn redact_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // ANSI 转义序列整段透传。
        if bytes[i] == 0x1b {
            let end = ansi_sequence_end(bytes, i);
            out.push_str(&line[i..end]);
            i = end;
            continue;
        }
        // 找一个 key 的起点。JSON 文件 layer 会把键名包在引号里（"password":"…"），
        // 控制台 layer 不带引号；两种都要认。
        let quote = if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            i += 1;
            Some(q)
        } else {
            None
        };
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
        {
            i += 1;
        }
        if i > start {
            let key = &line[start..i];
            let mut after_key = i;
            if let Some(q) = quote {
                if bytes.get(after_key) == Some(&q) {
                    after_key += 1;
                }
            }
            // 跳过空白与颜色码后看是否紧跟 '=' 或 ':'
            let j = skip_blank_and_ansi(bytes, after_key);
            let sep = bytes.get(j).copied();
            if matches!(sep, Some(b'=') | Some(b':')) {
                let mut v = skip_blank_and_ansi(bytes, j + 1);
                // 值的开引号也要跳过，否则 value 恒为空 → 敏感键永远不脱敏。
                if matches!(bytes.get(v), Some(b'"') | Some(b'\'')) {
                    v += 1;
                }
                let vstart = v;
                while v < bytes.len()
                    && !matches!(
                        bytes[v],
                        b' ' | b'\t'
                            | b','
                            | b';'
                            | b'}'
                            | b')'
                            | b']'
                            | b'&'
                            | b'"'
                            | b'\''
                            | 0x1b
                    )
                {
                    v += 1;
                }
                let value = &line[vstart..v];
                if let Some(q) = quote {
                    out.push(q as char);
                }
                out.push_str(key);
                if let Some(q) = quote {
                    if bytes.get(i) == Some(&q) {
                        out.push(q as char);
                    }
                }
                out.push_str(&line[after_key..vstart]);
                if is_sensitive_key(key) && !value.is_empty() {
                    out.push_str(REDACTED);
                } else {
                    // JSON 字段值整段被引号包着时，上层只按「字段名」判断是否敏感；
                    // `"error":"...?control_token=JWT"` / `"url":"...?token=..."` 的
                    // 值里仍嵌着敏感键值，必须再做一次内联扫描，否则凭据会原样落日志。
                    out.push_str(&redact_inline_secrets(value));
                }
                i = v;
                continue;
            }
            if let Some(q) = quote {
                out.push(q as char);
            }
            out.push_str(key);
            if let Some(q) = quote {
                if bytes.get(i) == Some(&q) {
                    out.push(q as char);
                }
            }
            continue;
        }
        if let Some(q) = quote {
            out.push(q as char);
        }
        // 非标识符字符，原样输出（按 char 边界推进，避免切坏 UTF-8）。
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 在一段文本里全局脱敏敏感键值（含 JSON 字符串值里的 URL query / 嵌套文本）。
///
/// 顶层 `redact_line` 只看外层键值对；`"error":"...?control_token=JWT..."` 这种
/// 引号包着的值会被整段跳过。这里不依赖外层结构逐字符扫 `key=value` / `key: value`，
/// 命中敏感键替换值；非敏感键只输出键本身并继续扫描其值，这样才能发现 URL 参数里
/// 的 `?token=` / `&control_token=`。`scheme://` 单独跳过，避免把 `https:` 当键值。
fn redact_inline_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let end = ansi_sequence_end(bytes, i);
            out.push_str(&input[i..end]);
            i = end;
            continue;
        }
        let prev_is_key = i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'-');
        let cur_is_key = bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-';
        if cur_is_key && !prev_is_key {
            let start = i;
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            let key = &input[start..j];
            let mut after_key = j;
            // JSON 引号键：`"control_token":"..."` 在键后先有闭合引号。
            if matches!(bytes.get(after_key), Some(b'"') | Some(b'\'')) {
                after_key += 1;
            }
            let s = skip_blank_and_ansi(bytes, after_key);
            let sep = bytes.get(s).copied();
            let url_scheme = sep == Some(b':')
                && bytes.get(s + 1) == Some(&b'/')
                && bytes.get(s + 2) == Some(&b'/');
            if matches!(sep, Some(b'=') | Some(b':')) && !url_scheme {
                let mut v = skip_blank_and_ansi(bytes, s + 1);
                if matches!(bytes.get(v), Some(b'"') | Some(b'\'')) {
                    v += 1;
                }
                let vstart = v;
                while v < bytes.len()
                    && !matches!(
                        bytes[v],
                        b' ' | b'\t'
                            | b','
                            | b';'
                            | b'}'
                            | b')'
                            | b']'
                            | b'&'
                            | b'"'
                            | b'\''
                            | 0x1b
                    )
                {
                    v += 1;
                }
                if v > vstart && is_sensitive_key(key) {
                    out.push_str(&input[start..vstart]);
                    out.push_str(REDACTED);
                    i = v;
                    continue;
                }
                // 非敏感 / 空值：只输出键，值继续逐字符扫描（找嵌套敏感参数）。
                out.push_str(&input[start..j]);
                i = j;
                continue;
            }
            out.push_str(&input[start..j]);
            i = j;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 跳过空白与 ANSI 转义序列，返回下一个「实义」字节位置。
///
/// 控制台 layer 把键名和等号都染了色（`\x1b[3mpassword\x1b[0m=`），
/// 只跳空白不跳颜色码就认不出键名，脱敏静默失效。
fn skip_blank_and_ansi(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b' ' || bytes[i] == b'\t' {
            i += 1;
        } else if bytes[i] == 0x1b {
            i = ansi_sequence_end(bytes, i);
        } else {
            break;
        }
    }
    i
}

/// 返回从 `start`（ESC 字节）开始的 ANSI 转义序列结束位置（不含）。
///
/// 支持 CSI（`ESC [ ... 0x40..=0x7e`）与 OSC（`ESC ] ... BEL` 或 `ESC \`）；
/// 其它形态只吃掉 ESC 本身，剩下的按普通字符处理——猜错了顶多漏一层颜色，
/// 不会把正常文本吞掉。
fn ansi_sequence_end(bytes: &[u8], start: usize) -> usize {
    match bytes.get(start + 1).copied() {
        Some(b'[') => {
            let mut i = start + 2;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    return i;
                }
            }
            bytes.len()
        }
        Some(b']') => {
            let mut i = start + 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return i + 1;
                }
                if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                    return i + 2;
                }
                i += 1;
            }
            bytes.len()
        }
        Some(_) => start + 2,
        None => start + 1,
    }
}

/// 路径穿越判定：`requested` 归一化后必须仍在 `root` 内。
///
/// 与 `httpd::fsguard::normalize_lexical` 同语义，但**不复用**：`config` 是最
/// 底层，不能反向依赖接入层；这里只做「拼出来的路径有没有跑出去」这一件事。
pub fn resolve_within(root: &Path, requested: &str) -> Result<PathBuf, SecurityError> {
    let mut out = PathBuf::new();
    for comp in Path::new(requested).components() {
        use std::path::Component;
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(SecurityError::PathEscape {
                        requested: requested.to_string(),
                    });
                }
            }
            Component::Normal(n) => out.push(n),
        }
    }
    let base = root.to_path_buf();
    let joined = if out.is_absolute() {
        out
    } else {
        base.join(out)
    };
    // 词法判定：拼出来的路径必须仍在 root 下。
    if joined != base && !joined.starts_with(&base) {
        return Err(SecurityError::PathEscape {
            requested: requested.to_string(),
        });
    }
    Ok(joined)
}

/// 文件名安全性（拒绝 `/`、`\`、NUL、`..`、空串、保留名）。
pub fn is_safe_file_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.len() > 255 {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    // Windows 保留字符与尾随点/空格（跨平台产物名必须两边都能落盘）。
    const BAD: [char; 9] = ['<', '>', ':', '"', '|', '?', '*', '\u{7f}', '\r'];
    if name.chars().any(|c| BAD.contains(&c) || (c as u32) < 0x20) {
        return false;
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    const RESERVED: [&str; 8] = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "LPT1", "LPT2"];
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    !RESERVED.contains(&stem.as_str())
}

/// 并发上限校验（0 或负数一律拒绝，而不是悄悄兜底成 1）。
///
/// 兜底成 1 会让「我配了 0 表示不限」的用户在不知情下只跑一路，而 0 到底
/// 是「不限」还是「禁用」本身就是歧义——直接拒绝，逼配置写清楚。
pub fn validate_concurrency(field: &'static str, value: i64) -> Result<usize, SecurityError> {
    if value <= 0 {
        return Err(SecurityError::OutOfRange { field, value });
    }
    // 上限 1024：再多也不会更快，只会把 fd 打光。
    if value > 1024 {
        return Err(SecurityError::OutOfRange { field, value });
    }
    Ok(value as usize)
}

/// 跨平台安全的文件名（把非法字符替换成 `_`）。
pub fn sanitize_file_name(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() || "/\\:*?\"<>|".contains(ch) {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    // 按字符截断（不能按字节，否则切坏中文）。
    let limited: String = trimmed.chars().take(120).collect();
    if limited.is_empty() {
        fallback.to_string()
    } else {
        limited
    }
}

/// 权限收紧（Unix：文件 0600 / 目录 0700；其它平台空操作）。
///
/// 由装配层在写完 `config.yml`、创建 `data/` 时调用。Windows 上靠 ACL 继承，
/// 这里不做等价实现（`icacls` 调用会引入新的外部进程出口）。
pub fn restrict_permissions(path: &Path, is_dir: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir {
            DIR_MODE_PRIVATE
        } else {
            FILE_MODE_SECRET
        };
        let meta = std::fs::metadata(path)?;
        let mut perms = meta.permissions();
        perms.set_mode(mode);
        std::fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, is_dir);
    }
    Ok(())
}

/// 敏感字段集合：全仓统一口径（`mask` 模块与日志脱敏共用）。
pub fn sensitive_keys() -> BTreeSet<&'static str> {
    [
        "password",
        "auth_token",
        "token",
        "cookie",
        "secret",
        "webhook",
        "api_key",
    ]
    .into_iter()
    .collect()
}

/// 出站 URL 的完整校验 + 脱敏（日志里打印 URL 的唯一入口）。
pub fn safe_url_for_log(raw: &str) -> String {
    let stripped = strip_userinfo(raw);
    match validate_outbound_url(&stripped) {
        Ok(u) => u,
        Err(_) => REDACTED.to_string(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn scheme_extraction_is_strict() {
        assert_eq!(scheme_of("https://a/b").as_deref(), Some("https"));
        assert_eq!(scheme_of("HTTP://a").as_deref(), Some("http"));
        // 没有 scheme
        assert_eq!(scheme_of("//a/b"), None);
        assert_eq!(scheme_of("/a/b"), None);
        assert_eq!(scheme_of("a/b:c"), None);
        // 非法首字符 / 非法字符
        assert_eq!(scheme_of("1http://a"), None);
        assert_eq!(scheme_of("ht tp://a"), None);
    }

    #[test]
    fn outbound_allows_only_http_and_https() {
        assert!(validate_outbound_url("https://a.com/x").is_ok());
        assert!(validate_outbound_url("http://127.0.0.1:8080/x").is_ok());
        for bad in [
            "file:///etc/passwd",
            "gopher://127.0.0.1:6379/_INFO",
            "data:text/html,<script>",
            "ftp://a/b",
            "javascript:alert(1)",
        ] {
            assert!(validate_outbound_url(bad).is_err(), "{bad} 应被拒绝");
        }
        assert!(!is_allowed_scheme("file:///x"));
        assert!(is_allowed_scheme("https://x"));
    }

    #[test]
    fn missing_host_is_rejected() {
        assert_eq!(
            validate_outbound_url("http:///path"),
            Err(SecurityError::MissingHost)
        );
        assert_eq!(validate_outbound_url(""), Err(SecurityError::MissingHost));
        // 只有 scheme 没有 // 也算缺 host
        assert!(validate_outbound_url("http:path").is_err());
    }

    #[test]
    fn userinfo_is_stripped_for_logging() {
        assert_eq!(
            strip_userinfo("http://user:pass@proxy.local:8080/x?y=1"),
            "http://proxy.local:8080/x?y=1"
        );
        assert_eq!(strip_userinfo("https://a.com/x"), "https://a.com/x");
        assert_eq!(strip_userinfo("not-a-url"), "not-a-url");
        assert_eq!(userinfo_password("http://u:p@h/").as_deref(), Some("p"));
        assert_eq!(userinfo_password("http://u@h/"), None);
    }

    #[test]
    fn sensitive_keys_are_detected() {
        for k in [
            "password",
            "Auth_Token",
            "cookie",
            "net.proxies.api_password",
        ] {
            assert!(is_sensitive_key(k), "{k} 应判敏感");
        }
        for k in ["url", "interval", "name", "staging"] {
            assert!(!is_sensitive_key(k), "{k} 不该判敏感");
        }
    }

    #[test]
    fn redaction_only_touches_sensitive_pairs() {
        assert_eq!(
            redact_line("token=abcdef123 url=https://a.com"),
            "token=*** url=https://a.com"
        );
        assert_eq!(
            redact_line("password: hunter2, interval: 20"),
            "password: ***, interval: 20"
        );
        // 不敏感键原样保留
        assert_eq!(redact_line("interval=20"), "interval=20");
        // 中文与非键值自由文本不受影响
        assert_eq!(redact_line("开始录制 房间 r1"), "开始录制 房间 r1");
    }

    #[test]
    fn json_log_line_redaction_keeps_valid_json() {
        // 数字/字符串/数组混合字段：原文本脱敏会把数字/数组换成裸 `***` 变成非法 JSON。
        let line = r#"{"timestamp":"2026-12-29T05:23:44.126+08:00","level":"INFO","fields":{"message":"pandatv 登录响应","set_cookie_headers":3,"set_cookie_lens":"48, 54","token":"abc123","url":"https://a.com/x?token=JWT&x=1"},"target":"vigilrec_sources::adapters::pandatv","filename":"crates/sources/src/adapters/pandatv.rs","line_number":329}"#;
        let out = redact_json_line(line).expect("JSON 行应走结构化脱敏");
        let v: serde_json::Value =
            serde_json::from_str(out.trim_end()).expect("脱敏后必须仍是合法 JSON");
        assert_eq!(v["timestamp"], "2026-12-29T05:23:44.126+08:00");
        assert_eq!(v["level"], "INFO");
        assert_eq!(v["fields"]["token"], REDACTED);
        // cookie* 键名敏感：数字也替换成字符串 `***`，不破坏 JSON 结构。
        assert_eq!(v["fields"]["set_cookie_headers"], REDACTED);
        assert_eq!(v["fields"]["set_cookie_lens"], REDACTED);
        // 非敏感字段值里的 URL token 仍要脱敏。
        let url = v["fields"]["url"].as_str().unwrap_or_default();
        assert!(url.contains("token=***"), "URL token 未脱敏: {url}");
        assert!(!url.contains("JWT"));
        // 非 JSON 文本行返回 None 由调用方走文本脱敏。
        assert!(redact_json_line("token=abc123").is_none());
        assert!(redact_json_line("{broken json").is_none());
        // 保留行尾换行
        let with_nl = redact_json_line("{\"fields\":{\"message\":\"ok\"}}\n").unwrap();
        assert!(with_nl.ends_with('\n'));
        // 长值/多行值压平并截断，不再输出大段原文
        let long = format!("{}\n\n第二段", "字".repeat(300));
        let line = serde_json::json!({"fields":{"message":"x","context":long}}).to_string();
        let out = redact_json_line(&line).unwrap();
        let v: serde_json::Value = serde_json::from_str(out.trim_end()).unwrap();
        let ctx = v["fields"]["context"].as_str().unwrap();
        assert!(!ctx.contains('\n'), "换行应被压平");
        assert!(ctx.contains("…(+"), "超长值应标注截断");
    }

    #[test]
    fn compact_log_value_flattens_and_caps() {
        assert_eq!(compact_log_value(" a \n\n b\t c "), "a b c");
        let out = compact_log_value(&"字".repeat(300));
        assert!(out.starts_with('字'));
        assert!(out.contains("…(+60字)"), "{out}");
        assert!(out.chars().count() <= MAX_LOG_FIELD_CHARS + 12);
    }

    #[test]
    fn secret_value_shapes_are_recognised() {
        assert!(looks_like_secret("Bearer abc"));
        assert!(looks_like_secret("sk-live-123"));
        assert!(looks_like_secret(&"a".repeat(32)));
        assert!(!looks_like_secret("20"));
        assert!(!looks_like_secret(""));
        assert!(!looks_like_secret("https://a.com/x"));
    }

    #[test]
    fn path_resolution_stays_inside_root() {
        let root = Path::new("/data/media");
        assert_eq!(
            resolve_within(root, "a/b.mp4").unwrap(),
            PathBuf::from("/data/media/a/b.mp4")
        );
        assert_eq!(
            resolve_within(root, "./a/../b.mp4").unwrap(),
            PathBuf::from("/data/media/b.mp4")
        );
        for bad in ["../etc/passwd", "a/../../x", "../../x"] {
            assert!(resolve_within(root, bad).is_err(), "{bad} 应判越界");
        }
    }

    #[test]
    fn file_name_safety_covers_windows_and_traversal() {
        assert!(is_safe_file_name("alice_20240101_120000.mp4"));
        assert!(is_safe_file_name("中文名.mp4"));
        for bad in [
            "", ".", "..", "a/b", "a\\b", "a\0b", "a:b", "a*", "CON", "x.",
        ] {
            assert!(!is_safe_file_name(bad), "{bad:?} 应判不安全");
        }
        assert!(!is_safe_file_name(&"a".repeat(300)));
    }

    #[test]
    fn sanitize_replaces_illegal_characters() {
        assert_eq!(sanitize_file_name("a/b:c", "fallback"), "a_b_c");
        assert_eq!(sanitize_file_name("   ", "fallback"), "fallback");
        assert_eq!(sanitize_file_name("..", "fallback"), "fallback");
        // 长中文名按字符截断，不切坏 UTF-8
        let long: String = "中".repeat(200);
        let out = sanitize_file_name(&long, "fallback");
        assert_eq!(out.chars().count(), 120);
    }

    #[test]
    fn concurrency_bounds_are_enforced() {
        assert_eq!(validate_concurrency("max_concurrent", 20).unwrap(), 20);
        for bad in [0, -1, 1025] {
            assert!(validate_concurrency("max_concurrent", bad).is_err());
        }
    }

    #[test]
    fn log_url_is_always_safe() {
        assert_eq!(safe_url_for_log("http://u:p@h/x"), "http://h/x");
        assert_eq!(safe_url_for_log("file:///etc/passwd"), REDACTED);
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            SecurityError::BadScheme {
                scheme: "file".into()
            }
            .code(),
            "security.bad_scheme"
        );
        assert_eq!(SecurityError::MissingHost.code(), "security.missing_host");
        assert_eq!(
            SecurityError::PathEscape {
                requested: "..".into()
            }
            .code(),
            "security.path_escape"
        );
        assert_eq!(
            SecurityError::CredentialLeak { where_: "log" }.code(),
            "security.credential_leak"
        );
        assert_eq!(
            SecurityError::OutOfRange {
                field: "x",
                value: 0
            }
            .code(),
            "security.out_of_range"
        );
    }

    #[test]
    fn sensitive_key_set_is_documented() {
        let keys = sensitive_keys();
        assert!(keys.contains("password"));
        assert!(keys.contains("auth_token"));
        assert_eq!(keys.len(), 7);
        assert_eq!(REDACTED, "***");
        assert_eq!(ALLOWED_SCHEMES, ["http", "https"]);
    }

    #[test]
    fn restrict_permissions_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("secret.txt");
        std::fs::write(&f, b"x").unwrap();
        restrict_permissions(&f, false).unwrap();
        restrict_permissions(&f, false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, FILE_MODE_SECRET);
        }
    }
}
