//! TL 序列化原语（MTProto 2.0 的「类型语言」最小组件集）。
//!
//! 只实现本 crate 真正用到的形状：`int`/`long`/`int128`/`int256`/`string`/`bytes`/
//! `bool`。不实现完整 TL schema 编译器——本 crate 只需要十来个方法，
//! 引入代码生成器会带进 schema 文件与构建期依赖，而收益只是省下几百行手写。
//!
//! **三处必须逐字节对齐的约定**：
//!
//! 1. 所有整数**小端**（TL 的 `int` 是 little-endian，与网络字节序相反，
//!    这是 MTProto 与大多数二进制协议最容易被写错的地方）。
//! 2. `string`/`bytes` 的长度前缀是**字节数**，且长度与内容一起参与 4 字节对齐
//!    填充；长度本身不含在填充计算里。`bytes` 长度 ≥ 254 时前缀变成
//!    `254 + 3 字节长度`，而 `string` 没有这个分支（TL 规定 string 最多 253 字节
//!    走短形式，更长一律走 `bytes` 风格的三字节长度）。
//! 3. `bool` 的 `true` 是 `0x997275b5`、`false` 是 `0xbc799737`——**不是** 1/0。
//!    写成 1 会让服务端把后续字节错位解析，报 `msg_id` 相关的莫名其妙错误。

/// `boolTrue` 的构造函数编号。
pub const BOOL_TRUE: u32 = 0x9972_75b5;
/// `boolFalse` 的构造函数编号。
pub const BOOL_FALSE: u32 = 0xbc79_9737;

/// 写出 `int`（4 字节小端）。
pub fn put_int(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// 写出一个构造函数编号。
///
/// **不能写成 `i32::try_from(ctor)`**：TL 构造器是 32 位无符号数，
/// `0xf35c6d01` 这类高位置 1 的值转 `i32` 会失败，`unwrap_or(0)` 之后
/// 序列化出来的是 `0x00000000`，服务端只会回 `unknown constructor`。
pub fn put_ctor(out: &mut Vec<u8>, ctor: u32) {
    out.extend_from_slice(&ctor.to_le_bytes());
}

/// 写出 `long`（8 字节小端）。
pub fn put_long(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// 写出 `double`（8 字节小端 IEEE754）。
pub fn put_double(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// 写出 `int128`（16 字节，按 little-endian 排列）。
pub fn put_int128(out: &mut Vec<u8>, v: &[u8; 16]) {
    out.extend_from_slice(v);
}

/// 写出 `int256`（32 字节）。
pub fn put_int256(out: &mut Vec<u8>, v: &[u8; 32]) {
    out.extend_from_slice(v);
}

/// 写出 `bool`。
pub fn put_bool(out: &mut Vec<u8>, v: bool) {
    put_int(
        out,
        if v {
            BOOL_TRUE as i32
        } else {
            BOOL_FALSE as i32
        },
    );
}

/// 写出裸字节并补齐 4 字节对齐（**不带长度前缀**）。
pub fn put_raw(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    pad_to_4(out.len(), out);
}

/// 把 `out` 补到 4 的倍数（`len` 是补齐前的长度，仅用于算填充量）。
fn pad_to_4(len: usize, out: &mut Vec<u8>) {
    let pad = (4 - len % 4) % 4;
    out.extend(std::iter::repeat_n(0u8, pad));
}

/// 写出 `bytes`（长度前缀 + 内容，**两者一起**补齐到 4 字节）。
///
/// **填充是按「前缀 + 内容」的总长算的，不是只补内容**——这是 TL 里最容易
/// 写错的一处：
///
/// - 空 bytes：`00` + 3 字节填充 = `00 00 00 00`（4 字节）。只补内容的话
///   会写出 1 个字节，后续所有字段错位 3 字节。
/// - 3 字节：`03` + 内容 = 4 字节，**不补**。只补内容会写出 5 字节。
/// - 长形式（≥254）：前缀固定 4 字节，此时才退化成「只补内容」。
///
/// 长度 ≥ 254 时前缀是 `254` 加三字节小端长度——**这个分支不能省**：
/// 上传分片正好 512KB，远超 253，写成单字节会让服务端把长度字段的后三字节
/// 当内容开头，整个请求错位。
pub fn put_bytes(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    if len < 254 {
        out.push(u8::try_from(len).unwrap_or(254));
    } else {
        out.push(254);
        let l = u32::try_from(len).unwrap_or(u32::MAX);
        let b = l.to_le_bytes();
        out.extend_from_slice(&b[..3]);
    }
    out.extend_from_slice(data);
    pad_to_4(out.len(), out);
}

/// 写出 `string`（与 `bytes` 同形；调用方保证是合法 UTF-8）。
pub fn put_string(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

/// 读取器：带游标的只读切片，越界一律返 `None` 而不是 panic。
///
/// 为什么不用 `Result`：解析失败的唯一原因是「对端给了不符合 schema 的字节」，
/// 上层统一转成一个错误码即可，逐层 `?` 只是噪音。
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// 构造。
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// 剩余字节数。
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// 当前游标。
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// 读 `n` 个原始字节。
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    /// 读 `int`。
    pub fn int(&mut self) -> Option<i32> {
        let b = self.take(4)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// 读一个构造函数编号（无符号 32 位）。
    ///
    /// 与 [`Reader::int`] 的区别只在符号：`0xf35c6d01` 这种高位置 1 的构造器
    /// 用 `int` 读出来是负数，`u32::try_from` 会失败。
    pub fn ctor(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// 读 `long`。
    pub fn long(&mut self) -> Option<i64> {
        let b = self.take(8)?;
        Some(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// 读 `int128`。
    pub fn int128(&mut self) -> Option<[u8; 16]> {
        let b = self.take(16)?;
        let mut out = [0u8; 16];
        out.copy_from_slice(b);
        Some(out)
    }

    /// 读 `int256`。
    pub fn int256(&mut self) -> Option<[u8; 32]> {
        let b = self.take(32)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(b);
        Some(out)
    }

    /// 读 `bytes`（自动跳过对齐填充）。
    ///
    /// 填充量按「前缀 + 内容」的总长算，与 [`put_bytes`] 对称。
    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let first = *self.take(1)?.first()?;
        let (len, header) = if first == 254 {
            let b = self.take(3)?;
            (
                usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], 0])).ok()?,
                4usize,
            )
        } else {
            (usize::from(first), 1usize)
        };
        let data = self.take(len)?;
        let pad = (4 - (header + len) % 4) % 4;
        if pad > 0 {
            self.take(pad)?;
        }
        Some(data)
    }

    /// 读 `string`。
    pub fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }

    /// 读 `bool` 的构造函数编号并转成 `bool`。
    pub fn bool(&mut self) -> Option<bool> {
        match u32::try_from(self.int()?).ok()? {
            BOOL_TRUE => Some(true),
            BOOL_FALSE => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_little_endian() {
        let mut out = Vec::new();
        put_int(&mut out, 0x0102_0304);
        put_long(&mut out, 0x0102_0304_0506_0708);
        assert_eq!(out[..4], [0x04, 0x03, 0x02, 0x01]);
        assert_eq!(out[4..], [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]);
    }

    #[test]
    fn bool_uses_constructor_ids_not_zero_one() {
        let mut out = Vec::new();
        put_bool(&mut out, true);
        put_bool(&mut out, false);
        assert_eq!(out, [0xb5, 0x75, 0x72, 0x99, 0x37, 0x97, 0x79, 0xbc]);
    }

    #[test]
    fn three_bytes_fit_exactly_and_need_no_padding() {
        // 1 字节前缀 + 3 字节内容 = 4，正好对齐，**不该再补**。
        let mut out = Vec::new();
        put_bytes(&mut out, b"abc");
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], 3);
        assert_eq!(&out[1..4], b"abc");
        let mut r = Reader::new(&out);
        assert_eq!(r.bytes(), Some(&b"abc"[..]));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn two_bytes_get_two_padding_bytes() {
        // 1 + 2 = 3 → 补 1 到 4。
        let mut out = Vec::new();
        put_bytes(&mut out, b"ab");
        assert_eq!(out.len(), 4);
        assert_eq!(out, [2, b'a', b'b', 0]);
        assert_eq!(Reader::new(&out).bytes(), Some(&b"ab"[..]));
    }

    #[test]
    fn long_bytes_use_three_byte_length() {
        let data = vec![7u8; 300];
        let mut out = Vec::new();
        put_bytes(&mut out, &data);
        assert_eq!(out[0], 254);
        assert_eq!(out[1..4], [0x2c, 0x01, 0x00]);
        // 4 字节前缀 + 300 字节内容（300 已 4 对齐，不再补）
        assert_eq!(out.len(), 4 + 300);
        let mut r = Reader::new(&out);
        assert_eq!(r.bytes().map(<[u8]>::len), Some(300));
    }

    #[test]
    fn exactly_254_bytes_takes_the_long_form() {
        // 254 是「短形式放不下」的第一个值，边界写错会在这里露出来。
        let mut out = Vec::new();
        put_bytes(&mut out, &vec![0u8; 254]);
        assert_eq!(out[0], 254);
        let mut r = Reader::new(&out);
        assert_eq!(r.bytes().map(<[u8]>::len), Some(254));
    }

    #[test]
    fn strings_round_trip_utf8() {
        let mut out = Vec::new();
        put_string(&mut out, "录制完成");
        let mut r = Reader::new(&out);
        assert_eq!(r.string().as_deref(), Some("录制完成"));
    }

    #[test]
    fn empty_bytes_is_four_aligned() {
        let mut out = Vec::new();
        put_bytes(&mut out, b"");
        assert_eq!(out, [0, 0, 0, 0]);
    }

    #[test]
    fn reader_never_panics_on_truncated_input() {
        let mut r = Reader::new(&[1, 2]);
        assert_eq!(r.int(), None);
        assert_eq!(r.long(), None);
        assert_eq!(r.int128(), None);
        assert_eq!(r.int256(), None);
        assert_eq!(r.bytes(), None);
        assert_eq!(r.string(), None);
        assert_eq!(r.bool(), None);
    }

    #[test]
    fn bytes_length_beyond_buffer_is_none() {
        // 声明 200 字节但只给 4 个。
        let mut r = Reader::new(&[200, 1, 2, 3]);
        assert_eq!(r.bytes(), None);
    }

    #[test]
    fn unknown_bool_constructor_is_none() {
        let mut out = Vec::new();
        put_int(&mut out, 0x1234_5678);
        assert_eq!(Reader::new(&out).bool(), None);
    }
}
