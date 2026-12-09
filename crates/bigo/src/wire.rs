//! Linkd 帧与底层 wire 编解码。
//!
//! 逐字节对齐 `refs/bigo-live-recorder/internal/bigolistener/protocol.go`：
//! - 帧头固定 10 字节：`u32` 小端总长（含帧头）+ `i32` URI + `i16` status=200；
//! - 所有整数小端；`string` / `blob` 都是 `u16` 长度前缀；
//! - `string map` 是 `i32` count + 若干 `string` 键值对，count 上限 4096。

use std::collections::BTreeMap;

use crate::error::BigoError;

/// Linkd 帧头长度（4 字节长度 + 4 字节 uri + 2 字节 status）。
pub const LINKD_HEADER_LEN: usize = 10;
/// Linkd 单帧上限（对齐参考 `maxFrameSize = 4 << 20`）。
pub const MAX_FRAME_SIZE: usize = 4 << 20;
/// string map 允许的最大键值对数量（对齐参考 `protocol.go` 的 4096）。
pub const MAX_STRING_MAP_ENTRIES: i32 = 4096;

/// 一个 Linkd 帧。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LinkdFrame {
    /// 协议 URI。
    pub uri: i32,
    /// 状态码；正常响应为 200。
    pub status: i16,
    /// 帧体。
    pub body: Vec<u8>,
}

// 手写 Debug：帧体可能含登录票据，避免直接 `{:?}` 时把凭据写进日志。
impl std::fmt::Debug for LinkdFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkdFrame")
            .field("uri", &self.uri)
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl LinkdFrame {
    /// 构造一个 `status=200` 的帧结构。
    pub fn new(uri: i32, body: Vec<u8>) -> Self {
        Self {
            uri,
            status: 200,
            body,
        }
    }
}

/// 编码一帧：`u32` 总长 + `i32` uri + `i16` status=200 + body。
///
/// 对齐参考 `marshalFrame`；总长包含 10 字节帧头。
pub fn marshal_frame(uri: i32, body: &[u8]) -> Vec<u8> {
    let total = LINKD_HEADER_LEN + body.len();
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_le_bytes());
    frame.extend_from_slice(&uri.to_le_bytes());
    frame.extend_from_slice(&200i16.to_le_bytes());
    frame.extend_from_slice(body);
    frame
}

/// 解析一帧。
///
/// 对齐参考 `parseFrame`：长度必须与真实字节数一致、至少 10 字节、至多 4 MiB。
pub fn parse_frame(frame: &[u8]) -> Result<LinkdFrame, BigoError> {
    if frame.len() < LINKD_HEADER_LEN {
        return Err(BigoError::InvalidFrame);
    }
    let length = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    if length > MAX_FRAME_SIZE {
        return Err(BigoError::FrameTooLarge);
    }
    if length != frame.len() {
        return Err(BigoError::InvalidFrame);
    }
    Ok(LinkdFrame {
        uri: i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]),
        status: i16::from_le_bytes([frame[8], frame[9]]),
        body: frame[LINKD_HEADER_LEN..].to_vec(),
    })
}

/// 小端 wire 编码器。
///
/// 对齐参考 `wireWriter`。所有写入都是追加，不返回错误；长度超过 `u16::MAX`
/// 时与参考 Go 实现的 `uint16(len(value))` 一样截断（调用方需先用
/// [`crate::linkd::Session::validate`] 限制票据/用户名大小）。
#[derive(Default, Clone)]
pub struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    /// 新建空编码器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 预留容量。
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// 已写入的字节。
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// 取出内部字节。
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// 当前长度。
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// 写入 `i8`。
    pub fn i8(&mut self, value: i8) {
        self.buf.push(value as u8);
    }

    /// 写入 `u16`（小端）。
    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// 写入 `i16`（小端）。
    pub fn i16(&mut self, value: i16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// 写入 `u32`（小端）。
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// 写入 `i32`（小端）。
    pub fn i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// 写入 `i64`（小端）。
    pub fn i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// 写入带 `u16` 长度前缀的字节串。
    pub fn blob(&mut self, value: &[u8]) {
        self.u16(value.len() as u16);
        self.buf.extend_from_slice(value);
    }

    /// 写入带 `u16` 长度前缀的 UTF-8 字符串。
    pub fn string(&mut self, value: &str) {
        self.blob(value.as_bytes());
    }

    /// 写入空 string map（`u32 0`）。
    pub fn empty_string_map(&mut self) {
        self.u32(0);
    }

    /// 写入 `u32` 列表：`u32` count + 逐项 `u32`。
    pub fn integer_list(&mut self, values: &[u32]) {
        self.u32(values.len() as u32);
        for value in values {
            self.u32(*value);
        }
    }
}

/// 小端 wire 读取器：所有越界读取都返回错误，绝不 panic。
#[derive(Debug, Clone)]
pub struct WireReader<'a> {
    data: &'a [u8],
    off: usize,
}

impl<'a> WireReader<'a> {
    /// 基于字节切片创建读取器。
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, off: 0 }
    }

    /// 剩余字节数。
    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.off)
    }

    /// 读取固定长度字节。
    pub fn take(&mut self, size: usize) -> Result<&'a [u8], BigoError> {
        if size > self.remaining() {
            return Err(BigoError::UnexpectedEof);
        }
        let value = &self.data[self.off..self.off + size];
        self.off += size;
        Ok(value)
    }

    /// 读取 `u16`（小端）。
    pub fn u16(&mut self) -> Result<u16, BigoError> {
        let value = self.take(2)?;
        Ok(u16::from_le_bytes([value[0], value[1]]))
    }

    /// 读取 `i32`（小端）。
    pub fn i32(&mut self) -> Result<i32, BigoError> {
        let value = self.take(4)?;
        Ok(i32::from_le_bytes([value[0], value[1], value[2], value[3]]))
    }

    /// 读取带 `u16` 长度前缀的字节串（返回拷贝）。
    pub fn blob(&mut self) -> Result<Vec<u8>, BigoError> {
        let size = self.u16()? as usize;
        Ok(self.take(size)?.to_vec())
    }

    /// 读取带 `u16` 长度前缀的字符串。
    ///
    /// 参考实现把字节直接转成 Go string（不校验 UTF-8）；Rust 里用
    /// `from_utf8_lossy` 保持「不因非 UTF-8 失败」的等价语义。
    pub fn string(&mut self) -> Result<String, BigoError> {
        let raw = self.blob()?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// 读取 string map：`i32` count + count 组 string 键值。
    ///
    /// 对齐参考 `wireReader.stringMap`：count 为负或超过 4096 直接拒绝。
    pub fn string_map(&mut self) -> Result<BTreeMap<String, String>, BigoError> {
        let count = self.i32()?;
        if !(0..=MAX_STRING_MAP_ENTRIES).contains(&count) {
            return Err(BigoError::InvalidMapSize);
        }
        let mut result = BTreeMap::new();
        for _ in 0..count {
            let key = self.string()?;
            let value = self.string()?;
            result.insert(key, value);
        }
        Ok(result)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_matches_reference_layout() {
        let body = vec![0xde, 0xad, 0xbe, 0xef];
        let raw = marshal_frame(512279, &body);
        assert_eq!(raw.len(), 14);
        assert_eq!(&raw[0..4], &14u32.to_le_bytes());
        assert_eq!(&raw[4..8], &512279i32.to_le_bytes());
        assert_eq!(&raw[8..10], &200i16.to_le_bytes());
        let frame = parse_frame(&raw).unwrap();
        assert_eq!(frame.uri, 512279);
        assert_eq!(frame.status, 200);
        assert_eq!(frame.body, body);
    }

    #[test]
    fn parse_frame_rejects_invalid_lengths() {
        assert_eq!(parse_frame(&[]), Err(BigoError::InvalidFrame));
        assert_eq!(parse_frame(&[0u8; 9]), Err(BigoError::InvalidFrame));

        let mut mismatch = marshal_frame(1, b"abc");
        mismatch[0..4].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(parse_frame(&mismatch), Err(BigoError::InvalidFrame));

        let mut huge = marshal_frame(1, b"abc");
        huge[0..4].copy_from_slice(&((MAX_FRAME_SIZE as u32) + 1).to_le_bytes());
        assert_eq!(parse_frame(&huge), Err(BigoError::FrameTooLarge));
    }

    #[test]
    fn wire_writer_encodes_expected_bytes() {
        let mut w = WireWriter::new();
        w.i8(-1);
        w.u16(0x1234);
        w.i16(-2);
        w.u32(0x0102_0304);
        w.i32(-3);
        w.i64(-4);
        w.string("ab");
        w.blob(&[0xff]);
        w.integer_list(&[7, 8]);
        w.empty_string_map();

        let mut want = Vec::new();
        want.push(0xff);
        want.extend_from_slice(&0x1234u16.to_le_bytes());
        want.extend_from_slice(&(-2i16).to_le_bytes());
        want.extend_from_slice(&0x0102_0304u32.to_le_bytes());
        want.extend_from_slice(&(-3i32).to_le_bytes());
        want.extend_from_slice(&(-4i64).to_le_bytes());
        want.extend_from_slice(&2u16.to_le_bytes());
        want.extend_from_slice(b"ab");
        want.extend_from_slice(&1u16.to_le_bytes());
        want.push(0xff);
        want.extend_from_slice(&2u32.to_le_bytes());
        want.extend_from_slice(&7u32.to_le_bytes());
        want.extend_from_slice(&8u32.to_le_bytes());
        want.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(w.as_slice(), want.as_slice());
        assert_eq!(w.len(), want.len());
        assert!(!w.is_empty());
        assert!(WireWriter::with_capacity(32).as_slice().is_empty());
    }

    #[test]
    fn wire_reader_rejects_out_of_bounds() {
        let mut r = WireReader::new(&[1, 2, 3]);
        assert_eq!(r.remaining(), 3);
        assert_eq!(r.take(2).unwrap(), &[1, 2]);
        assert_eq!(r.remaining(), 1);
        assert_eq!(r.take(2), Err(BigoError::UnexpectedEof));
        assert_eq!(r.u16(), Err(BigoError::UnexpectedEof));
        assert_eq!(r.i32(), Err(BigoError::UnexpectedEof));

        let mut blob = WireReader::new(&[5, 0, 1, 2]);
        assert_eq!(blob.blob(), Err(BigoError::UnexpectedEof));
        let mut string = WireReader::new(&[5, 0, 1, 2, 3, 4, 5]);
        assert_eq!(string.string().unwrap(), "\u{1}\u{2}\u{3}\u{4}\u{5}");
    }

    #[test]
    fn string_map_rejects_negative_and_oversized_counts() {
        let negative_bytes = (-1i32).to_le_bytes();
        let mut negative = WireReader::new(&negative_bytes);
        assert_eq!(negative.string_map(), Err(BigoError::InvalidMapSize));

        let huge_bytes = (MAX_STRING_MAP_ENTRIES + 1).to_le_bytes();
        let mut huge = WireReader::new(&huge_bytes);
        assert_eq!(huge.string_map(), Err(BigoError::InvalidMapSize));
    }

    #[test]
    fn string_map_reads_pairs_in_wire_order() {
        let mut w = WireWriter::new();
        w.i32(2);
        w.string("hls");
        w.string("https://cdn.example/live.m3u8");
        w.string("cdn");
        w.string("example");
        let mut r = WireReader::new(w.as_slice());
        let map = r.string_map().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("hls").map(String::as_str),
            Some("https://cdn.example/live.m3u8")
        );
        assert_eq!(map.get("cdn").map(String::as_str), Some("example"));
        assert_eq!(r.remaining(), 0);
    }
}
