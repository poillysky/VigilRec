//! 多彩封面图 **零 App** 直连取图（TCP `36.158.250.17:7955`）。
//!
//! 2026-12-11 实测打通（主文档 §34）：封面走 kiwi 数据面的独立 TCP 通道，帧格式：
//!
//! ```text
//! 请求 = [56B route] + XOR(route[18], HTTP 明文)
//! 响应 = [16B 会话头] + XOR(同 key, HTTP 响应)
//! body = `<mode iv="BASE64">3</mode>` + 密文
//! 明文 = Rabbit(md5("91a40035e075a5bb39fd8010d1479508"), iv8) XOR 密文
//! ```
//!
//! route 由 [`super::route::build_route_now`] 凭空生成（route_id=0x1aa=kiwi_cdn），
//! 不依赖 App / 抓包 / 节点池。路径 = `/images/{128|256|512}` + f20。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use md5::{Digest, Md5};

use super::crypto::{base64_decode, xor_byte, xor_multi};
use super::rabbit::Rabbit;
use super::route::{build_route_now, ROUTE_ID_KIWI_CDN};
use super::KiwiError;

/// 图片数据面节点（节点池取不到 `kiwi_cdn` 时的兜底，实测长期可用）。
const HOST: &str = "36.158.250.17";
const PORT: u16 = 7955;

/// 封面 Rabbit 密钥的 ascii 源串（`0x80fd60` keygen 输出）。
const KEY_ASCII: &[u8] = b"91a40035e075a5bb39fd8010d1479508";

/// 单次取图尝试的默认超时。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(6);
/// 节点偶发超时/400（疑似限流），内部重试次数。
const ATTEMPTS: usize = 3;

/// 取一张封面并解密；`path` = 房间详情的 `f20`（如 `/u/1672/4815/28/head/x.jpg`）。
///
/// 返回 `(扩展名, 明文字节)`，扩展名为 `jpg` / `png` / `bin`。
pub fn fetch_cover(
    path: &str,
    size: u16,
    timeout: Duration,
) -> Result<(String, Vec<u8>), KiwiError> {
    let timeout = if timeout.is_zero() {
        ATTEMPT_TIMEOUT
    } else {
        timeout
    };
    let mut last: Option<KiwiError> = None;
    for (host, port) in cover_addrs(timeout) {
        for _ in 0..ATTEMPTS {
            match fetch_once(&host, port, path, size, timeout) {
                Ok(v) => return Ok(v),
                Err(e) => last = Some(e),
            }
        }
    }
    Err(last.unwrap_or_else(|| KiwiError::msg("封面取图失败")))
}

/// 候选节点：节点池 `kiwi_cdn` 优先，静态 7955 兜底（gid 48 常常不在池里）。
fn cover_addrs(timeout: Duration) -> Vec<(String, u16)> {
    let mut out = Vec::with_capacity(2);
    if let Ok(pool) = super::bootstrap::pool_cached(timeout) {
        if let Some((ip, port)) = pool.node_by_name("kiwi_cdn") {
            out.push((ip, port));
        }
    }
    out.push((HOST.to_string(), PORT));
    out
}

fn fetch_once(
    host: &str,
    port: u16,
    path: &str,
    size: u16,
    timeout: Duration,
) -> Result<(String, Vec<u8>), KiwiError> {
    let route = build_route_now(ROUTE_ID_KIWI_CDN, 0x12);
    let key = route[18];

    let url = format!("/images/{size}{path}");
    let req = format!(
        "GET {url} HTTP/1.1\r\n\
         user-agent: Dart/3.13 (dart:io)\r\n\
         keep-alive: timeout=30, max=100\r\n\
         accept-encoding: gzip\r\n\
         host: 127.0.0.1:34113\r\n\r\n"
    );
    let mut frame = route;
    frame.extend_from_slice(&xor_byte(req.as_bytes(), key));

    let addr = (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .ok_or_else(|| KiwiError::msg(format!("解析封面节点失败 {host}:{port}")))?;
    let mut sock = TcpStream::connect_timeout(&addr, timeout)?;
    sock.set_read_timeout(Some(timeout))?;
    sock.set_write_timeout(Some(timeout))?;
    sock.write_all(&frame)?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(e) => return Err(e.into()),
        };
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > 16 {
            let decoded = xor_byte(&raw[16..], key);
            if let Some(total) = http_total_len(&decoded) {
                if decoded.len() >= total {
                    break;
                }
            }
        }
    }
    if raw.len() <= 16 {
        return Err(KiwiError::msg("封面节点无响应"));
    }

    let decoded = xor_byte(&raw[16..], key);
    let head_end =
        find_sub(&decoded, b"\r\n\r\n").ok_or_else(|| KiwiError::msg("封面响应缺少 HTTP 头"))?;
    let head = String::from_utf8_lossy(&decoded[..head_end]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(KiwiError::msg(format!("封面节点返回 {status}")));
    }
    decrypt_body(&decoded[head_end + 4..])
}

/// HTTP 响应总长（头 + body）；`Content-Length` 缺失时返回 `None`。
fn http_total_len(decoded: &[u8]) -> Option<usize> {
    let head_end = find_sub(decoded, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&decoded[..head_end]);
    let mut len = None;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse::<usize>().ok();
            }
        }
    }
    len.map(|n| head_end + 4 + n)
}

/// 解 `<mode iv="...">3</mode>` + 密文。
fn decrypt_body(body: &[u8]) -> Result<(String, Vec<u8>), KiwiError> {
    const PREFIX: &[u8] = b"<mode iv=\"";
    if !body.starts_with(PREFIX) {
        return Err(KiwiError::msg("封面响应不是 <mode iv> 加密体"));
    }
    let rest = &body[PREFIX.len()..];
    let quote = rest
        .iter()
        .position(|&b| b == b'"')
        .ok_or_else(|| KiwiError::msg("封面 <mode iv> 缺少引号"))?;
    let iv_b64 = std::str::from_utf8(&rest[..quote])
        .map_err(|e| KiwiError::msg(format!("封面 iv 非 UTF-8: {e}")))?;
    let iv = base64_decode(iv_b64)?;
    if iv.len() != 8 {
        return Err(KiwiError::msg(format!("封面 iv 非 8 字节: {}", iv.len())));
    }
    let after = &rest[quote + 1..];
    let close =
        find_sub(after, b"</mode>").ok_or_else(|| KiwiError::msg("封面 <mode> 缺少结束标签"))?;
    let cipher = &after[close + b"</mode>".len()..];
    if cipher.is_empty() {
        return Err(KiwiError::msg("封面密文为空"));
    }

    let key = Md5::digest(KEY_ASCII);
    let mut rb = Rabbit::new(key.as_slice(), &iv);
    let ks = rb.key_stream(cipher.len());
    let plain = xor_multi(cipher, &ks);
    let ext = if plain.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if plain.starts_with(b"\x89PNG") {
        "png"
    } else if plain.starts_with(b"GIF8") {
        "gif"
    } else {
        "bin"
    };
    Ok((ext.to_string(), plain))
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_synthetic_rabbit_body() {
        // 用同一个 Rabbit 加密一段 JPEG 头，验证解密链自洽。
        let iv = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let key = Md5::digest(KEY_ASCII);
        let plain = b"\xff\xd8\xff\xe0fake-jpeg-body".to_vec();
        let mut rb = Rabbit::new(key.as_slice(), &iv);
        let ks = rb.key_stream(plain.len());
        let cipher = xor_multi(&plain, &ks);
        let mut body = format!("<mode iv=\"{}\">3</mode>", base64_encode(&iv)).into_bytes();
        body.extend_from_slice(&cipher);

        let (ext, out) = decrypt_body(&body).expect("解密");
        assert_eq!(ext, "jpg");
        assert_eq!(out, plain);
    }

    #[test]
    fn rejects_unencrypted_body() {
        assert!(decrypt_body(b"\xff\xd8\xffplain").is_err());
    }

    fn base64_encode(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(b)
    }
}
