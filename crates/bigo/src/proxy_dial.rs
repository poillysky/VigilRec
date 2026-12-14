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
use tokio::net::{TcpStream, UdpSocket};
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
    socks5_greet_and_auth(&mut stream, &proxy).await?;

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

/// 多嘉宾语音房的 UDP 隧道。
///
/// 参考 `network.DialContext(..., "udp", ...)`
/// （`refs/bigo-live-recorder/internal/network/socks.go:15-96`）：
/// 直连可直发；SOCKS5 走 RFC 1928 UDP ASSOCIATE；HTTP 代理无法承载 UDP，
/// 必须明确报错而不是悄悄直连——悄悄直连会被媒体服务器按源 IP 拒绝，
/// 表现为「连上了但永远没有音频」。
pub enum UdpTunnel {
    /// 直连：UDP 套接字已 `connect` 到媒体服务器。
    Direct(UdpSocket),
    /// SOCKS5 UDP ASSOCIATE。
    Socks(SocksUdp),
}

/// SOCKS5 的 UDP 关联：控制 TCP 一旦关闭，代理就撤销关联，必须一直持有。
pub struct SocksUdp {
    udp: UdpSocket,
    /// RFC 1928：UDP 关联绑定在这条 TCP 上。
    _control: TcpStream,
    /// 目标地址（ATYP + addr + BE port），每个数据报前缀都带它。
    target: Vec<u8>,
    /// 接收中继缓冲（RSV + FRAG + 源地址 + 负载）。
    scratch: Vec<u8>,
}

impl UdpTunnel {
    /// 建立到 `host:port` 的 UDP 隧道。
    pub async fn dial(proxy_url: Option<&str>, host: &str, port: u16) -> Result<Self, BigoError> {
        match proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "direct")
        {
            None => {
                let socket = UdpSocket::bind("0.0.0.0:0")
                    .await
                    .map_err(|e| BigoError::Io(format!("绑定 UDP 套接字失败: {e}")))?;
                socket
                    .connect((host, port))
                    .await
                    .map_err(|e| BigoError::Io(format!("UDP 连接 {host}:{port} 失败: {e}")))?;
                Ok(Self::Direct(socket))
            }
            Some(url) => {
                let parsed = Url::parse(url)
                    .map_err(|e| BigoError::Io(format!("代理地址无效 {url}: {e}")))?;
                if !matches!(parsed.scheme(), "socks5" | "socks5h") {
                    return Err(BigoError::Io(
                        "HTTP 代理无法转发多嘉宾 UDP 音频；请改用支持 UDP 的 SOCKS5 或 TUN 模式"
                            .into(),
                    ));
                }
                let target = encode_socks_address(host, port)?;
                let (control, relay) = socks5_udp_associate(&parsed).await?;
                let udp = UdpSocket::bind("0.0.0.0:0")
                    .await
                    .map_err(|e| BigoError::Io(format!("绑定 SOCKS5 UDP 套接字失败: {e}")))?;
                udp.connect(relay).await.map_err(|e| {
                    BigoError::Io(format!("连接 SOCKS5 UDP 中继 {relay} 失败: {e}"))
                })?;
                Ok(Self::Socks(SocksUdp {
                    udp,
                    _control: control,
                    target,
                    scratch: vec![0u8; 65536],
                }))
            }
        }
    }

    /// 发送一个数据报（SOCKS5 模式下自动加中继头）。
    pub fn poll_send(
        &self,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self {
            Self::Direct(socket) => socket.poll_send(cx, data),
            Self::Socks(socks) => socks.poll_send(cx, data),
        }
    }

    /// 接收一个数据报（SOCKS5 模式下自动剥离中继头）。
    pub fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self {
            Self::Direct(socket) => socket.poll_recv(cx, buf),
            Self::Socks(socks) => socks.poll_recv(cx, buf),
        }
    }
}

impl SocksUdp {
    fn poll_send(
        &self,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if data.len() + 3 + self.target.len() > 65507 {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SOCKS5 UDP 数据报超过 65507 字节",
            )));
        }
        let mut packet = Vec::with_capacity(3 + self.target.len() + data.len());
        packet.extend_from_slice(&[0, 0, 0]);
        packet.extend_from_slice(&self.target);
        packet.extend_from_slice(data);
        match self.udp.poll_send(cx, &packet) {
            std::task::Poll::Ready(Ok(n)) if n == packet.len() => {
                std::task::Poll::Ready(Ok(data.len()))
            }
            std::task::Poll::Ready(Ok(_)) => {
                std::task::Poll::Ready(Err(std::io::Error::other("SOCKS5 UDP 中继短写")))
            }
            std::task::Poll::Ready(Err(err)) => std::task::Poll::Ready(Err(err)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut datagram = tokio::io::ReadBuf::new(&mut self.scratch);
        match self.udp.poll_recv(cx, &mut datagram) {
            std::task::Poll::Ready(Ok(())) => {}
            std::task::Poll::Ready(Err(err)) => return std::task::Poll::Ready(Err(err)),
            std::task::Poll::Pending => return std::task::Poll::Pending,
        }
        let filled = datagram.filled().len();
        // RSV(3) + 源地址（ATYP + addr + port）。源地址必须消费掉，
        // 不能把音频字节当成 SOCKS 框架去解析。
        let body = match strip_socks_header(&self.scratch[..filled]) {
            Ok(body) => body,
            Err(err) => return std::task::Poll::Ready(Err(err)),
        };
        let n = body.len().min(buf.remaining());
        buf.put_slice(&body[..n]);
        std::task::Poll::Ready(Ok(()))
    }
}

/// 剥掉 SOCKS5 UDP 响应的 `RSV(3) + 源地址`，返回负载切片。
fn strip_socks_header(packet: &[u8]) -> std::io::Result<&[u8]> {
    if packet.len() < 4 || packet[0] != 0 || packet[1] != 0 || packet[2] != 0 {
        return Err(std::io::Error::other("非法或分片的 SOCKS5 UDP 数据报"));
    }
    let (length, header) = match packet[3] {
        0x01 => (4usize, 4),
        0x04 => (16usize, 4),
        0x03 => {
            let Some(first) = packet.get(4) else {
                return Err(std::io::Error::other("SOCKS5 UDP 源地址截断"));
            };
            (usize::from(*first), 5)
        }
        _ => return Err(std::io::Error::other("未知的 SOCKS5 地址类型")),
    };
    let end = header + length + 2;
    if packet.len() < end {
        return Err(std::io::Error::other("SOCKS5 UDP 源地址截断"));
    }
    Ok(&packet[end..])
}

/// 目标地址编码（ATYP + addr + BE port）。
fn encode_socks_address(host: &str, port: u16) -> Result<Vec<u8>, BigoError> {
    let mut packet = Vec::new();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            packet.push(0x01);
            packet.extend_from_slice(&ip.octets());
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            packet.push(0x04);
            packet.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            if host.len() > 255 {
                return Err(BigoError::Io("SOCKS5 目标主机名过长".into()));
            }
            packet.push(0x03);
            packet.push(host.len() as u8);
            packet.extend_from_slice(host.as_bytes());
        }
    }
    packet.extend_from_slice(&port.to_be_bytes());
    Ok(packet)
}

/// SOCKS5 UDP ASSOCIATE，返回 `(控制连接, 中继地址)`。
async fn socks5_udp_associate(proxy: &Url) -> Result<(TcpStream, std::net::SocketAddr), BigoError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (phost, pport) = proxy_endpoint(proxy)?;
    let mut stream = TcpStream::connect((phost.as_str(), pport))
        .await
        .map_err(|e| BigoError::Io(format!("连接 SOCKS5 代理 {phost}:{pport} 失败: {e}")))?;
    socks5_greet_and_auth(&mut stream, proxy).await?;

    // UDP ASSOCIATE：目标留空（0.0.0.0:0），真实目标写在每个数据报头里。
    let req = [0x05u8, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    stream
        .write_all(&req)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 UDP ASSOCIATE 发送失败: {e}")))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 UDP ASSOCIATE 响应失败: {e}")))?;
    if head[0] != 0x05 {
        return Err(BigoError::Io("SOCKS5 UDP ASSOCIATE 版本不符".into()));
    }
    if head[1] != 0x00 {
        return Err(BigoError::Io(format!(
            "SOCKS5 UDP ASSOCIATE 被拒绝（REP={}）",
            head[1]
        )));
    }
    let (mut host, port) = read_socks_address(&mut stream, head[3]).await?;
    if host.is_empty() || port == 0 {
        return Err(BigoError::Io("SOCKS5 代理给出的 UDP 中继地址非法".into()));
    }
    // 中继地址为 0.0.0.0（代理没填）时回落到代理自身的 IP。
    if host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified())
    {
        host = phost.clone();
    }
    let relay = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| BigoError::Io(format!("解析 SOCKS5 UDP 中继地址失败: {e}")))?
        .next()
        .ok_or_else(|| BigoError::Io("SOCKS5 UDP 中继地址无解析结果".into()))?;
    Ok((stream, relay))
}

/// SOCKS5 问候 + 认证（RFC 1928 / RFC 1929）。
async fn socks5_greet_and_auth(stream: &mut TcpStream, proxy: &Url) -> Result<(), BigoError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let has_auth = !proxy.username().is_empty();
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
        0x00 => Ok(()),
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
            Ok(())
        }
        0xFF => Err(BigoError::Io("SOCKS5 代理不接受任何认证方式".into())),
        m => Err(BigoError::Io(format!("SOCKS5 代理选择未知认证方式 {m}"))),
    }
}

/// 读取 SOCKS5 地址（`ATYP` 已由调用方读出），返回 `(host, port)`。
async fn read_socks_address(stream: &mut TcpStream, atyp: u8) -> Result<(String, u16), BigoError> {
    use tokio::io::AsyncReadExt as _;
    let mut tail = [0u8; 2];
    let host = match atyp {
        0x01 => {
            let mut addr = [0u8; 4];
            stream
                .read_exact(&mut addr)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 读 BND.ADDR(v4) 失败: {e}")))?;
            std::net::Ipv4Addr::from(addr).to_string()
        }
        0x04 => {
            let mut addr = [0u8; 16];
            stream
                .read_exact(&mut addr)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 读 BND.ADDR(v6) 失败: {e}")))?;
            std::net::Ipv6Addr::from(addr).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 读域名长度失败: {e}")))?;
            let mut host = vec![0u8; usize::from(len[0])];
            stream
                .read_exact(&mut host)
                .await
                .map_err(|e| BigoError::Io(format!("SOCKS5 读域名失败: {e}")))?;
            String::from_utf8_lossy(&host).to_string()
        }
        other => return Err(BigoError::Io(format!("SOCKS5 未知地址类型 {other}"))),
    };
    stream
        .read_exact(&mut tail)
        .await
        .map_err(|e| BigoError::Io(format!("SOCKS5 读 BND.PORT 失败: {e}")))?;
    Ok((host, u16::from_be_bytes(tail)))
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
