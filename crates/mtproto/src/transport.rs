//! MTProto 的 TCP 传输层（abridged 分帧）。
//!
//! Telegram 的裸 TCP 传输有三种：abridged、intermediate、padded-intermediate。
//! 这里只实现 **abridged**——它是 DC 的默认端口（443 之外的 80/5222 也支持），
//! 分帧最省字节，且服务端在 `req_pq_multi` 阶段不做区分。
//!
//! 分帧规则（abridged）：
//!
//! - 长度 < 127：单字节表示**载荷字节数 ÷ 4**（abridged 的长度单位是 4 字节字数）。
//! - 字数 ≥ 127：首字节 `0x7f`，后跟 **3 字节小端字数**。
//!
//! **载荷长度必须是 4 的倍数**，这不是分帧要求而是 MTProto 的要求
//! （加密块按 16 字节对齐，明文按 4 字节对齐）。分帧层不补齐——补齐是
//! 调用方的责任，分帧层静默补齐会让「发出去的字节数」与「服务端收到的
//! 消息长度」不一致，表现为 `msg_id` 校验失败。
//!
//! 一次连接的开头要发 `0xef` 作为「我要用 abridged」的声明，服务端回
//! 4 字节（`0xeeeeeeee` 表示没有错误）。**漏发这个字节服务端会按
//! intermediate 解析**，于是把我们的第一个字节当长度高位，读到一个天文数字
//! 的长度后挂起等待，直到超时。

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// abridged 的传输声明字节。
pub const ABRIDGED_MAGIC: u8 = 0xef;

/// 声明成功后服务端回的确认。
pub const ABRIDGED_ACK: [u8; 4] = [0xee, 0xee, 0xee, 0xee];

/// 单帧上限。
///
/// Telegram 的 `upload.saveBigFilePart` 单块是 512KB，加密后 512KB + 24 字节
/// 头部再按 16 对齐，远小于此值。设 4MB 是为了给「多个方法合并成一个
/// 容器消息」留余量，同时防止对端声明一个天文数字让我们分配几十 GB。
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Telegram DC 地址（生产环境）。
///
/// 只列 IPv4：DC 的 IPv6 地址在不同区域不一致，而 IPv4 是全局固定的。
/// `dc_id` 从 1 开始，与 `auth_key` 里记录的 DC 必须一致——会话在 DC2 建立、
/// 却连到 DC4 上传，服务端会回 `AUTH_KEY_UNREGISTERED`。
pub const DC_ADDRESSES: [(u8, &str); 5] = [
    (1, "149.154.175.53:443"),
    (2, "149.154.167.51:443"),
    (3, "149.154.175.100:443"),
    (4, "149.154.167.91:443"),
    (5, "91.108.56.130:443"),
];

/// 传输层错误。
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// 找不到 DC。
    #[error("未知 DC {0}")]
    UnknownDc(u8),
    /// 连接失败。
    #[error("连接 {addr} 失败：{source}")]
    Connect {
        /// 目标地址。
        addr: String,
        /// 底层错误。
        source: std::io::Error,
    },
    /// 读写失败。
    #[error("传输读写失败：{0}")]
    Io(#[from] std::io::Error),
    /// 对端声明了超限的帧。
    #[error("帧长 {got} 超过上限 {limit}")]
    FrameTooLarge {
        /// 实际长度。
        got: usize,
        /// 上限。
        limit: usize,
    },
    /// 连接被对端关闭。
    #[error("连接已关闭")]
    Closed,
    /// 传输声明被拒。
    #[error("abridged 声明被拒：{0:?}")]
    Rejected([u8; 4]),
}

/// 一帧的字节表示（便于单测，不需要真连接）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// 载荷。
    pub payload: Vec<u8>,
}

impl Frame {
    /// 构造。
    pub fn new(payload: Vec<u8>) -> Self {
        Self { payload }
    }

    /// 编码成线上字节（不含传输声明）。
    pub fn encode(&self) -> Vec<u8> {
        let len = self.payload.len();
        debug_assert_eq!(len % 4, 0, "abridged 载荷长度必须是 4 的倍数（当前 {len}）");
        // abridged 的长度按「4 字节字数」计（官方：packet length / 4）。
        let words = len / 4;
        let mut out = Vec::with_capacity(len + 4);
        if words < 127 {
            out.push(u8::try_from(words).unwrap_or(127));
        } else {
            out.push(0x7f);
            let w = u32::try_from(words).unwrap_or(u32::MAX);
            out.extend_from_slice(&w.to_le_bytes()[..3]);
        }
        out.extend_from_slice(&self.payload);
        out
    }
}

/// 从字节流里解出一帧（返回 `(frame, consumed)`）。
///
/// 数据不够时返 `Ok(None)`——调用方继续读。**不能把「不够」当错误**：
/// TCP 是流，一次 `read` 拿到半帧是常态。
pub fn decode_frame(buf: &[u8]) -> Result<Option<(Frame, usize)>, TransportError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    let (len, header) = if first < 127 {
        (usize::from(first) * 4, 1usize)
    } else if first == 0x7f {
        if buf.len() < 4 {
            return Ok(None);
        }
        let l = u32::from_le_bytes([buf[1], buf[2], buf[3], 0]);
        (
            usize::try_from(l).unwrap_or(usize::MAX).saturating_mul(4),
            4usize,
        )
    } else {
        // 0x7e / 0x7f 之外的首字节 ≥127 是非法长度（abridged 没有三字节以上的分支）。
        return Err(TransportError::FrameTooLarge {
            got: usize::from(first),
            limit: 126,
        });
    };
    if len > MAX_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge {
            got: len,
            limit: MAX_FRAME_BYTES,
        });
    }
    let total = header + len;
    if buf.len() < total {
        return Ok(None);
    }
    Ok(Some((Frame::new(buf[header..total].to_vec()), total)))
}

/// 一条已建立的 abridged 连接。
#[derive(Debug)]
pub struct AbridgedTransport {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl AbridgedTransport {
    /// 连接指定 DC 并完成 abridged 声明。
    pub async fn connect(dc_id: u8) -> Result<Self, TransportError> {
        let addr = DC_ADDRESSES
            .iter()
            .find(|(id, _)| *id == dc_id)
            .map(|(_, a)| *a)
            .ok_or(TransportError::UnknownDc(dc_id))?;
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| TransportError::Connect {
                addr: addr.to_string(),
                source,
            })?;
        let mut me = Self {
            stream,
            buf: Vec::new(),
        };
        me.stream.write_all(&[ABRIDGED_MAGIC]).await?;
        me.stream.flush().await?;
        let mut ack = [0u8; 4];
        me.stream.read_exact(&mut ack).await?;
        if ack != ABRIDGED_ACK {
            return Err(TransportError::Rejected(ack));
        }
        Ok(me)
    }

    /// 写一帧。
    pub async fn write_frame(&mut self, frame: &Frame) -> Result<(), TransportError> {
        self.stream.write_all(&frame.encode()).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// 读一帧（内部缓冲，处理半帧）。
    pub async fn read_frame(&mut self) -> Result<Frame, TransportError> {
        loop {
            if let Some((frame, used)) = decode_frame(&self.buf)? {
                self.buf.drain(..used);
                return Ok(frame);
            }
            let mut chunk = [0u8; 8192];
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(TransportError::Closed);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// 关闭。
    pub async fn close(mut self) {
        let _ = self.stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_frame_uses_one_length_byte() {
        let f = Frame::new(vec![1, 2, 3, 4]);
        // 载荷 4 字节 = 1 个 4 字节字数 → 长度字节是 1，不是 4。
        assert_eq!(f.encode(), vec![1, 1, 2, 3, 4]);
    }

    #[test]
    fn long_frame_uses_three_length_bytes() {
        let f = Frame::new(vec![0u8; 600]);
        let enc = f.encode();
        assert_eq!(enc[0], 0x7f);
        // 600 / 4 = 150 = 0x96
        assert_eq!(enc[1..4], [0x96, 0x00, 0x00]);
        assert_eq!(enc.len(), 4 + 600);
    }

    #[test]
    fn boundary_126_stays_short_and_127_goes_long() {
        // 字数 126 = 504 字节；字数 127 = 508 字节。
        assert_eq!(Frame::new(vec![0u8; 504]).encode()[0], 126);
        assert_eq!(Frame::new(vec![0u8; 508]).encode()[0], 0x7f);
    }

    #[test]
    fn decode_returns_none_until_the_whole_frame_arrives() {
        let f = Frame::new(vec![9u8; 12]);
        let enc = f.encode();
        assert_eq!(decode_frame(&enc[..3]).expect("不报错"), None);
        assert_eq!(decode_frame(&[]).expect("不报错"), None);
        let (got, used) = decode_frame(&enc).expect("不报错").expect("够长");
        assert_eq!(got, f);
        assert_eq!(used, enc.len());
    }

    #[test]
    fn decode_waits_for_the_three_length_bytes_too() {
        let f = Frame::new(vec![7u8; 200]);
        let enc = f.encode();
        // 只有 0x7f 和两字节长度
        assert_eq!(decode_frame(&enc[..3]).expect("不报错"), None);
        assert!(decode_frame(&enc).expect("不报错").is_some());
    }

    #[test]
    fn decode_rejects_an_illegal_length_byte() {
        let err = decode_frame(&[0x80]).expect_err("应该报错");
        assert!(matches!(
            err,
            TransportError::FrameTooLarge { got: 128, .. }
        ));
    }

    #[test]
    fn decode_rejects_an_oversized_declaration() {
        let mut buf = vec![0x7f];
        let l = u32::try_from(MAX_FRAME_BYTES / 4 + 1).expect("放得下");
        buf.extend_from_slice(&l.to_le_bytes()[..3]);
        let err = decode_frame(&buf).expect_err("应该报错");
        assert!(matches!(err, TransportError::FrameTooLarge { .. }));
    }

    #[test]
    fn decode_consumes_exactly_one_frame() {
        let a = Frame::new(vec![1u8; 4]);
        let b = Frame::new(vec![2u8; 4]);
        let mut buf = a.encode();
        buf.extend_from_slice(&b.encode());
        let (first, used) = decode_frame(&buf).expect("不报错").expect("够长");
        assert_eq!(first, a);
        let (second, _) = decode_frame(&buf[used..]).expect("不报错").expect("够长");
        assert_eq!(second, b);
    }

    #[test]
    fn every_dc_has_a_unique_id() {
        let mut ids: Vec<u8> = DC_ADDRESSES.iter().map(|(id, _)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
        for (_, addr) in DC_ADDRESSES {
            assert!(addr.contains(':'), "地址必须带端口：{addr}");
        }
    }
}
