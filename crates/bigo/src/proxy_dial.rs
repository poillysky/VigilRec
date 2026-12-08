//! Linkd 拨号的代理隧道。
//!
//! BIGO 的 Linkd 服务器（`164.90.67.6:54953` 等默认地址）会对**源 IP**做地域/
//! 风险限制：直连时 prepare-login 直接返回业务码 10「源 IP 被限制」。参考实现
//! `bigo-live-recorder` 通过 `network.Route`（HTTP/SOCKS 代理）把 Linkd 拨号
//! 挂到可达出口（`refs/bigo-live-recorder/internal/bigolistener/hub.go:500-501`
//! `network.WithRoute`）。本项目此前 `TcpDialer` 只有裸 `TcpStream::connect`，
//! 所以带降级账号时原生取流必失败、只能回退网页（网页又常空 → 录不了）。
//!
//! 这里实现一个最小可用的代理隧道拨号器：给定 `proxy_url`（`http(s)://` 或
//! `socks5://`），对目标 `host:port` 建立隧道，产出的字节流可直接交给
//! [`crate::linkd::connect`] 做 RSA 交换 + RC4 登录。

use base64::Engine as _;
use tokio::net::TcpStream;
use url::Url;

use crate::error::BigoError;

/// 隧道流类型。
///
/// HTTP CONNECT 与 SOCKS5 两条路径即便先和代理握手，最终承载的仍是到代理的一条
/// **裸 `TcpStream`**（代理只是把这条 TCP 的字节转发到目标），所以隧道结果就是
/// `TcpStream`，无需 `Box<dyn>`。这样它可直接喂给
/// [`crate::native::NativeMediaSession`]（要求 `T = tokio::net::TcpStream`）与
/// [`crate::linkd::connect`]（要求 `AsyncRead + AsyncWrite + Unpin + Send`）。
pub type TunnelStream = TcpStream;

/// 把 `host:port` 按代理协议封装成隧道。
///
/// - `proxy_url` 为空或 `direct` → 直接 `TcpStream::connect`；
/// - `http` / `https` → 发送 `CONNECT host:port HTTP/1.1`，读 200 建隧道
///   （`https` 目前等价 `http`，因为 Linkd 目标是裸 TCP，不走 TLS-to-proxy）；
/// - `socks5` / `socks5h` → 走 SOCKS5 CONNECT（`socks5h` 远端解析域名）。
pub async fn dial_tunnel(
    proxy_url: Option<&str>,
    host: &str,
    port: u16,
) -> Result<TunnelStream, BigoError> {
    match proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "direct")
    {
        None => {
            let stream = TcpStream::connect((host, port))
                .await
                .map_err(|err| BigoError::Io(format!("connect {host}:{port}: {err}")))?;
            Ok(stream)
        }
        Some(url) => {
            let parsed =
                Url::parse(url).map_err(|e| BigoError::Io(format!("代理地址无效 {url}: {e}")))?;
            match parsed.scheme() {
                "http" | "https" => http_connect(parsed, host, port).await,
                "socks5" | "socks5h" => socks5_connect(parsed, host, port).await,
                other => Err(BigoError::Io(format!("不支持的代理协议: {other}"))),
            }
        }
    }
}

/// 代理主机与端口（缺端口按 scheme 取默认）。
fn proxy_endpoint(url: &Url) -> Result<(String, u16), BigoError> {
    let host = url
        .host_str()
        .ok_or_else(|| BigoError::Io("代理 URL 缺少主机".into()))?
        .to_string();
    let port = url
        .port_or_known_default()
        .unwrap_or_else(|| match url.scheme() {
            "socks5" | "socks5h" => 1080,
            _ => 80,
        });
    Ok((host, port))
}

/// HTTP CONNECT 隧道（对齐代理 `CONNECT host:port` 语义）。
async fn http_connect(proxy: Url, host: &str, port: u16) -> Result<TunnelStream, BigoError> {
    let (phost, pport) = proxy_endpoint(&proxy)?;
    let mut stream = TcpStream::connect((phost.as_str(), pport))
        .await
        .map_err(|e| BigoError::Io(format!("连接代理 {phost}:{pport} 失败: {e}")))?;

    let target = format!("{host}:{port}");
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    // URL 内嵌 user:pass 时附带 Basic 认证；独立 auth 字段由装配层拼进 URL。
    if !proxy.username().is_empty() {
        let user = proxy.username();
        let pass = proxy.password().unwrap_or("");
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");

    use tokio::io::AsyncWriteExt as _;
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| BigoError::Io(format!("写代理 CONNECT 失败: {e}")))?;

    // 读到 HTTP 头结束（空行）。只解析状态码，不回显代理响应（可能带凭据）。
    let status = read_http_connect_status(&mut stream).await?;
    if status != 200 {
        return Err(BigoError::Io(format!(
            "代理拒绝隧道 CONNECT（HTTP {status}）"
        )));
    }
    Ok(stream)
}

/// 从代理响应里解析 `CONNECT` 的状态码。
async fn read_http_connect_status(stream: &mut TcpStream) -> Result<u16, BigoError> {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .await
            .map_err(|e| BigoError::Io(format!("读代理 CONNECT 响应失败: {e}")))?;
        if n == 0 {
            return Err(BigoError::Io("代理在 CONNECT 响应前断开".into()));
        }
        buf.push(byte[0]);
        // 头以 \r\n\r\n 结束，或首行里已经能拿到状态码就先判（部分代理无 body）。
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 8192 {
            return Err(BigoError::Io("代理 CONNECT 响应头过长".into()));
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| BigoError::Io("代理 CONNECT 响应缺少状态码".into()))?;
    Ok(status)
}

/// SOCKS5 CONNECT（RFC 1928），无认证 / 用户名密码认证（RFC 1929）。
async fn socks5_connect(proxy: Url, host: &str, port: u16) -> Result<TunnelStream, BigoError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (phost, pport) = proxy_endpoint(&proxy)?;
    let mut stream = TcpStream::connect((phost.as_str(), pport))
        .await
        .map_err(|e| BigoError::Io(format!("连接 SOCKS5 代理 {phost}:{pport} 失败: {e}")))?;

    let has_auth = !proxy.username().is_empty();
    // 问候：客户端支持的认证方式。
    let methods: &[u8] = if has_auth { &[0x00, 0x02] } else { &[0x00] };
    let mut greet = vec![0x05u8, methods.len() as u8];
    greet.extend_from_slice(methods);
    stream
        .write_all(&greet)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 问候失败: {e}")))?;

    let mut resp = [0u8; 2];
    stream
        .read_exact(&mut resp)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 问候响应失败: {e}")))?;
    if resp[0] != 0x05 {
        return Err(BigoError::Io("SOCKS5 代理版本不符".into()));
    }
    match resp[1] {
        0x00 => {}
        0x02 => {
            let user = proxy.username().as_bytes();
            let pass = proxy.password().unwrap_or("").as_bytes();
            let mut auth = vec![0x01u8, user.len() as u8];
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream
                .write_all(&auth)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 认证发送失败: {e}")))?;
            let mut ar = [0u8; 2];
            stream
                .read_exact(&mut ar)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 认证响应失败: {e}")))?;
            if ar[1] != 0x00 {
                return Err(BigoError::Io("SOCKS5 认证被拒绝".into()));
            }
        }
        0xFF => return Err(BigoError::Io("SOCKS5 代理不接受任何认证方式".into())),
        m => return Err(BigoError::Io(format!("SOCKS5 代理选择未知认证方式 {m}"))),
    }

    // CONNECT 请求：优先域名远端解析（socks5h / 通用更稳）。
    let host_bytes = host.as_bytes();
    if host.len() > 255 {
        return Err(BigoError::Io("SOCKS5 目标主机名过长".into()));
    }
    let mut req = vec![0x05u8, 0x01, 0x00, 0x03, host_bytes.len() as u8];
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 CONNECT 发送失败: {e}")))?;

    // 响应：VER REP RSV ATYP BND.ADDR BND.PORT。
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 CONNECT 响应失败: {e}")))?;
    if head[0] != 0x05 {
        return Err(BigoError::Io("SOCKS5 CONNECT 响应版本不符".into()));
    }
    if head[1] != 0x00 {
        return Err(BigoError::Io(format!(
            "SOCKS5 CONNECT 被拒绝（REP={}）",
            head[1]
        )));
    }
    // 丢弃 BND.ADDR。
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 4];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 丢弃 BND.ADDR(v4) 失败: {e}")))?;
        }
        0x04 => {
            let mut skip = [0u8; 16];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 丢弃 BND.ADDR(v6) 失败: {e}")))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 读 BND.ADDR 长度失败: {e}")))?;
            let mut skip = vec![0u8; len[0] as usize];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 丢弃 BND.ADDR(域名) 失败: {e}")))?;
        }
        a => return Err(BigoError::Io(format!("SOCKS5 未知地址类型 {a}"))),
    }
    let mut bnd_port = [0u8; 2];
    stream
        .read_exact(&mut bnd_port)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 丢弃 BND.PORT 失败: {e}")))?;
    Ok(stream)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn direct_connects_when_proxy_empty() {
        // 起一个本地监听，直连应能连上。
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let stream = dial_tunnel(None, "127.0.0.1", addr.port()).await;
        assert!(stream.is_ok(), "直连应成功: {:?}", stream.err());
        let _ = handle.await;
    }

    #[tokio::test]
    async fn http_connect_tunnel_succeeds_against_fake_proxy() {
        // 假 HTTP 代理：读 CONNECT 首行，回 200。
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            // 保持连接，让隧道建立方读到 200 即可。
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });
        let proxy = format!("http://{}", addr);
        let stream = dial_tunnel(Some(&proxy), "example.com", 54953).await;
        assert!(
            stream.is_ok(),
            "HTTP CONNECT 建隧道应成功: {:?}",
            stream.err()
        );
    }

    #[tokio::test]
    async fn http_connect_non_200_is_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        let proxy = format!("http://{}", addr);
        let stream = dial_tunnel(Some(&proxy), "example.com", 54953).await;
        assert!(stream.is_err(), "非 200 应报错");
    }
}
