//! `pJoinChannel2`：向 BIGO 媒体服务查询原生推流连接参数。
//!
//! 参考 `refs/bigo-live-recorder/internal/bigo/native.go`：
//! - 请求固定 31 字节小端（sequence / viewer uid / sid / flag 4283 / appID 60 /
//!   version 10），是「同一账号已登录的 Linkd 连接」上的 QueryAccount 载荷；
//! - 响应前后兼容：已知字段读完后，尾部新字段按固定宽度跳读；缺失尾部允许，
//!   但**截断或集合长度越界必须报错**，不能把坏包当「没有该字段」。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::BigoError;

/// QueryAccount 的查询 URI（pJoinChannel2）。
pub const PJOIN_CHANNEL2_URI: u32 = 5064;
/// QueryAccount 的响应 URI（pJoinChannel2Res）。
pub const PJOIN_CHANNEL2_RES_URI: u32 = 1224;
/// 客户端 AppID。
pub const PJOIN_CHANNEL2_APP_ID: u32 = 60;
/// 默认 flag（4283 = 0x10bb）。
pub const PJOIN_CHANNEL2_DEFAULT_FLAG: u16 = 4283;
/// 客户端协议版本。
pub const PJOIN_CHANNEL2_VERSION: u32 = 10;
/// 单个集合允许的最大元素数，防恶意长度撑爆内存。
pub const MAX_NATIVE_COLLECTION_ITEMS: u32 = 4096;

static PJOIN_CLIENT_SEQ: AtomicU32 = AtomicU32::new(0);

/// 下一个请求序号；0 保留（服务端视为无效），回绕时跳过。
pub fn next_pjoin_seq() -> u32 {
    loop {
        let sequence = PJOIN_CLIENT_SEQ
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if sequence != 0 {
            return sequence;
        }
    }
}

/// 媒体代理：数字 IPv4 + 短端口列表。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaProxy {
    /// IPv4 的 `u32` 小端表示。
    pub ip: u32,
    /// TCP 端口。
    pub tcp: Vec<u16>,
    /// UDP 端口。
    pub udp: Vec<u16>,
}

/// `pJoinChannelRes` 解码结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PJoinChannelRes {
    /// 业务码（200 成功；404 房间不存在）。
    pub code: u16,
    /// 回显的请求序号。
    pub sequence: u32,
    /// 源 ID。
    pub source: u32,
    /// 频道 ID（房间 ID 低 32 位）。
    pub sid: u32,
    /// 观众/主播 UID。
    pub uid: u32,
    /// 媒体票据（原生 TCP 登录用）。
    pub cookie: Vec<u8>,
    /// 时间戳。
    pub timestamp: u32,
    /// 媒体代理列表（原生音视频）。
    pub media: Vec<MediaProxy>,
    /// 视频代理列表（多嘉宾画面）。
    pub video: Vec<MediaProxy>,
    /// 尾部扩展键值（`hls` 为网页播放地址）。
    pub extra: BTreeMap<String, String>,
    /// 房间标志位（多嘉宾/语音判定）。
    pub flags: u32,
}

/// 编码 pJoinChannel2 请求体（31 字节）。
pub fn marshal_pjoin_channel2(sequence: u32, viewer: u32, sid: u32) -> [u8; 31] {
    let mut body = [0u8; 31];
    body[0..4].copy_from_slice(&sequence.to_le_bytes());
    body[4..8].copy_from_slice(&viewer.to_le_bytes());
    body[8..12].copy_from_slice(&sid.to_le_bytes());
    body[12..14].copy_from_slice(&PJOIN_CHANNEL2_DEFAULT_FLAG.to_le_bytes());
    body[18] = 1;
    body[19..23].copy_from_slice(&PJOIN_CHANNEL2_APP_ID.to_le_bytes());
    body[27..31].copy_from_slice(&PJOIN_CHANNEL2_VERSION.to_le_bytes());
    body
}

/// 解码 pJoinChannelRes。
///
/// `code != 200` 是**合法业务响应**（如 404 房间已结束），返回 `Ok` 由调用方判定；
/// 只有字节流问题才返回 `Err`。
pub fn unmarshal_pjoin_channel_res(body: &[u8]) -> Result<PJoinChannelRes, BigoError> {
    let mut r = NativeReader::new(body);
    let code = r.u16();
    let sequence = r.u32();
    if let Some(err) = r.err {
        return Err(err);
    }
    let mut result = PJoinChannelRes {
        code,
        sequence,
        ..Default::default()
    };
    if code != 200 {
        return Ok(result);
    }

    result.source = r.u32();
    result.sid = r.u32();
    result.uid = r.u32();
    result.cookie = r.blob().to_vec();
    result.timestamp = r.u32();
    r.u32(); // 保留字段
    result.media = r.proxies();
    result.video = r.proxies();

    // 尾部增量字段：协议加字段时按固定宽度跳读，缺失则停止。
    if r.wants() {
        r.take(8);
    }
    if r.wants() {
        r.skip_list(8);
    }
    if r.wants() {
        result.flags = r.u32();
    }
    if r.wants() {
        r.take(2);
    }
    if r.wants() {
        r.take(1);
        r.skip_list(8);
    }
    if r.wants() {
        r.take(8);
    }
    if r.wants() {
        r.take(8);
    }
    if r.wants() {
        r.skip_list(12);
    }
    if r.wants() {
        for _ in 0..r.count(2) {
            r.blob();
            if r.err.is_some() {
                break;
            }
        }
    }
    if r.wants() {
        for _ in 0..r.count(4) {
            let key = String::from_utf8_lossy(r.blob()).into_owned();
            let value = String::from_utf8_lossy(r.blob()).into_owned();
            result.extra.insert(key, value);
            if r.err.is_some() {
                break;
            }
        }
    }
    if r.wants() {
        r.skip_list(8);
        r.skip_list(8);
    }

    r.finish()?;
    Ok(result)
}

/// 带长度边界的读游标：所有 `take` 都先校验剩余字节。
struct NativeReader<'a> {
    data: &'a [u8],
    off: usize,
    err: Option<BigoError>,
}

impl<'a> NativeReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            off: 0,
            err: None,
        }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.off)
    }

    /// 还能继续读（无错误且仍有字节）。
    fn wants(&self) -> bool {
        self.err.is_none() && self.remaining() > 0
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.err.is_some() {
            return None;
        }
        if n > self.remaining() {
            self.err = Some(BigoError::UnexpectedEof);
            return None;
        }
        let value = &self.data[self.off..self.off + n];
        self.off += n;
        Some(value)
    }

    fn u16(&mut self) -> u16 {
        match self.take(2) {
            Some(b) => u16::from_le_bytes([b[0], b[1]]),
            None => 0,
        }
    }

    fn u32(&mut self) -> u32 {
        match self.take(4) {
            Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            None => 0,
        }
    }

    fn blob(&mut self) -> &'a [u8] {
        let n = self.u16() as usize;
        self.take(n).unwrap_or(&[])
    }

    /// 读一个集合长度，并用「最小元素字节数 × 个数 <= 剩余」兜底。
    fn count(&mut self, min_bytes: usize) -> usize {
        let n = self.u32();
        if self.err.is_some() {
            return 0;
        }
        if n > MAX_NATIVE_COLLECTION_ITEMS
            || u64::from(n) * min_bytes as u64 > self.remaining() as u64
        {
            self.err = Some(BigoError::InvalidCollection);
            return 0;
        }
        n as usize
    }

    fn skip_list(&mut self, width: usize) {
        let n = self.count(width);
        self.take(n * width);
    }

    fn proxies(&mut self) -> Vec<MediaProxy> {
        let count = self.count(12);
        let mut proxies = Vec::new();
        for _ in 0..count {
            let ip = self.u32();
            let mut tcp = Vec::new();
            for _ in 0..self.count(2) {
                tcp.push(self.u16());
            }
            let mut udp = Vec::new();
            for _ in 0..self.count(2) {
                udp.push(self.u16());
            }
            if self.err.is_some() {
                break;
            }
            proxies.push(MediaProxy { ip, tcp, udp });
        }
        proxies
    }

    fn finish(self) -> Result<(), BigoError> {
        if let Some(err) = self.err {
            return Err(err);
        }
        if self.remaining() != 0 {
            return Err(BigoError::TrailingBytes);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::room::RoomKind;

    fn push16(b: &mut Vec<u8>, v: u16) {
        b.extend_from_slice(&v.to_le_bytes());
    }

    fn push32(b: &mut Vec<u8>, v: u32) {
        b.extend_from_slice(&v.to_le_bytes());
    }

    fn push64(b: &mut Vec<u8>, v: u64) {
        b.extend_from_slice(&v.to_le_bytes());
    }

    fn push_blob(b: &mut Vec<u8>, s: &str) {
        push16(b, s.len() as u16);
        b.extend_from_slice(s.as_bytes());
    }

    /// 与参考实现 `nativeResponseFixture` 逐字节一致。
    fn native_response_fixture(hls: &str) -> Vec<u8> {
        let mut b = Vec::new();
        push16(&mut b, 200);
        for v in [7u32, 900_000_001, 0xf000_002a, 900_000_002] {
            push32(&mut b, v);
        }
        push_blob(&mut b, "ticket");
        push32(&mut b, 123);
        push32(&mut b, 456);
        // 一个代理：数字 IP、两个 TCP 端口、一个 UDP 端口。
        push32(&mut b, 1);
        push32(&mut b, 0x0102_0304);
        push32(&mut b, 2);
        push16(&mut b, 443);
        push16(&mut b, 8443);
        push32(&mut b, 1);
        push16(&mut b, 3478);
        push32(&mut b, 0); // video proxy list
        push64(&mut b, 1); // source timestamp
        push32(&mut b, 0); // source map
        push32(&mut b, 0); // flags
        push16(&mut b, 0); // proxy type
        b.push(0); // echo type
        push32(&mut b, 0); // echo list
        push64(&mut b, 900_000_002);
        push64(&mut b, 0x1234_5678_f000_002a);
        push32(&mut b, 0); // microphone map
        push32(&mut b, 1); // CDN strings
        push_blob(&mut b, "cdn.example");
        if hls.is_empty() {
            push32(&mut b, 0);
        } else {
            push32(&mut b, 1);
            push_blob(&mut b, "hls");
            push_blob(&mut b, hls);
        }
        push32(&mut b, 1);
        push64(&mut b, 3);
        push32(&mut b, 0);
        b
    }

    #[test]
    fn pjoin_channel2_wire_format_matches_reference() {
        let got = marshal_pjoin_channel2(0x0102_0304, 0x1020_3040, 0xf000_002a);
        let want = [
            0x04, 0x03, 0x02, 0x01, 0x40, 0x30, 0x20, 0x10, 0x2a, 0x00, 0x00, 0xf0, 0xbb, 0x10,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x3c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a,
            0x00, 0x00, 0x00,
        ];
        assert_eq!(got.to_vec(), want.to_vec());
    }

    #[test]
    fn parses_numeric_proxy_addresses_and_extra_map() {
        const URL: &str = "https://cdn.example/source.m3u8";
        let got = unmarshal_pjoin_channel_res(&native_response_fixture(URL)).unwrap();
        assert_eq!(got.code, 200);
        assert_eq!(got.sequence, 7);
        assert_eq!(got.sid, 0xf000_002a);
        assert_eq!(got.uid, 900_000_002);
        assert_eq!(got.extra.get("hls").map(String::as_str), Some(URL));
        assert_eq!(got.media.len(), 1);
        assert_eq!(got.media[0].ip, 0x0102_0304);
        assert_eq!(got.media[0].tcp, vec![443, 8443]);
        assert_eq!(got.media[0].udp, vec![3478]);
        assert!(got.video.is_empty());
    }

    #[test]
    fn rejects_truncation_and_unbounded_collection_counts() {
        let b = native_response_fixture("https://cdn.example/source.m3u8");
        for size in [0, 1, 6, 17, 18, 19, 25, 33, 35, b.len() - 1] {
            assert!(
                unmarshal_pjoin_channel_res(&b[..size]).is_err(),
                "接受截断响应 {size} 字节"
            );
        }
        for count in [u32::MAX, 4097, 1000] {
            let mut bad = b.clone();
            bad[34..38].copy_from_slice(&count.to_le_bytes());
            assert!(
                unmarshal_pjoin_channel_res(&bad).is_err(),
                "接受非法集合长度 {count}"
            );
        }
    }

    #[test]
    fn allows_older_suffix_versions() {
        let b = native_response_fixture("");
        // 必填字段与两个代理列表在 60 字节处结束。
        let got = unmarshal_pjoin_channel_res(&b[..60]).unwrap();
        assert_eq!(got.room_kind(), RoomKind::Unknown);
    }

    #[test]
    fn rejects_trailing_unknown_bytes() {
        let mut b = native_response_fixture("https://cdn.example/source.m3u8");
        b.push(0xff);
        assert_eq!(
            unmarshal_pjoin_channel_res(&b),
            Err(BigoError::TrailingBytes)
        );
    }

    #[test]
    fn room_classification_requires_both_explicit_flags() {
        for (name, flags, want) in [
            ("normal video", 0u32, RoomKind::Unknown),
            ("camera multi-guest", 1 << 2, RoomKind::HybridMultiGuest),
            ("single voice", 1 << 4, RoomKind::Unknown),
            (
                "audio multi-guest",
                (1 << 2) | (1 << 4),
                RoomKind::AudioMultiGuest,
            ),
            (
                "audio multi-guest with others",
                (1 << 2) | (1 << 4) | (1 << 8),
                RoomKind::AudioMultiGuest,
            ),
        ] {
            let mut body = native_response_fixture("");
            body[72..76].copy_from_slice(&flags.to_le_bytes());
            let got = unmarshal_pjoin_channel_res(&body).unwrap();
            assert_eq!(got.room_kind(), want, "{name}");
        }
    }

    #[test]
    fn rejection_retains_provider_code() {
        let mut body = Vec::new();
        push16(&mut body, 403);
        push32(&mut body, 7);
        let got = unmarshal_pjoin_channel_res(&body).unwrap();
        assert_eq!(got.code, 403);
        assert_eq!(got.sequence, 7);
    }

    #[test]
    fn reader_stops_after_error() {
        let mut r = NativeReader::new(&[1]);
        r.u32();
        assert_eq!(r.err, Some(BigoError::UnexpectedEof));
        assert!(r.take(1).is_none());
    }

    #[test]
    fn sequence_is_nonzero_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            let seq = next_pjoin_seq();
            assert_ne!(seq, 0);
            assert!(seen.insert(seq), "重复序号 {seq}");
        }
    }
}
