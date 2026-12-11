//! protobuf 最小实现（只用到 varint / length-delimited）。
//!
//! 对齐 `refs/girlcams/app/internal/kiwi/crypto.go` 的 `varint/pbInt/pbBytes/parseProto`。

use std::collections::HashMap;

/// 解析出的字段值：wire=0 为 uint64，wire=2 为字节串。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PbValue {
    U64(u64),
    Bytes(Vec<u8>),
}

impl PbValue {
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            PbValue::Bytes(b) => Some(b),
            PbValue::U64(_) => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            PbValue::U64(v) => Some(*v),
            PbValue::Bytes(_) => None,
        }
    }
}

/// varint 编码。
pub(crate) fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            return out;
        }
    }
}

/// 编码 int 字段（wire=0）。
pub(crate) fn pb_int(field: i32, value: i64) -> Vec<u8> {
    let mut out = varint(u64::from(field as u32) << 3);
    out.extend_from_slice(&varint(value as u64));
    out
}

/// 编码 bytes/string 字段（wire=2）。
pub(crate) fn pb_bytes(field: i32, value: &[u8]) -> Vec<u8> {
    let mut out = varint((u64::from(field as u32) << 3) | 2);
    out.extend_from_slice(&varint(value.len() as u64));
    out.extend_from_slice(value);
    out
}

/// 编码 string 字段。
pub(crate) fn pb_string(field: i32, value: &str) -> Vec<u8> {
    pb_bytes(field, value.as_bytes())
}

/// 解析 protobuf。未知 wire 类型直接截断（对齐参考实现）。
pub(crate) fn parse_proto(buf: &[u8]) -> HashMap<i32, PbValue> {
    parse_fields(buf)
        .into_iter()
        .map(|(field, _, value)| (field, value))
        .collect()
}

/// 保留重复字段顺序的解析结果，供 `room/get_info_by_ids` 这类 repeated 消息使用。
pub(crate) fn parse_fields(buf: &[u8]) -> Vec<(i32, u8, PbValue)> {
    let mut result = Vec::new();
    let mut idx = 0usize;
    while idx < buf.len() {
        let (key, n) = read_varint(&buf[idx..]);
        if n == 0 {
            break;
        }
        idx += n;
        let field = (key >> 3) as i32;
        let wire = key & 7;
        match wire {
            0 => {
                let (v, n) = read_varint(&buf[idx..]);
                if n == 0 {
                    return result;
                }
                idx += n;
                result.push((field, wire as u8, PbValue::U64(v)));
            }
            2 => {
                let (len, n) = read_varint(&buf[idx..]);
                if n == 0 {
                    return result;
                }
                idx += n;
                let len = len as usize;
                if idx + len > buf.len() {
                    return result;
                }
                result.push((
                    field,
                    wire as u8,
                    PbValue::Bytes(buf[idx..idx + len].to_vec()),
                ));
                idx += len;
            }
            _ => return result,
        }
    }
    result
}

/// 读 varint；返回 `(值, 消耗字节数)`，失败时字节数为 0。
fn read_varint(buf: &[u8]) -> (u64, usize) {
    let mut v: u64 = 0;
    let mut shift: u32 = 0;
    for (i, &b) in buf.iter().enumerate() {
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return (v, i + 1);
        }
        shift += 7;
        if shift > 63 {
            return (0, 0);
        }
    }
    (0, 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn proto_round_trip() {
        let mut buf = pb_int(1, 7);
        buf.extend_from_slice(&pb_string(2, "channel-abc"));
        buf.extend_from_slice(&pb_bytes(4, &[0x01, 0x02]));

        let m = parse_proto(&buf);
        assert_eq!(Some(7), m.get(&1).and_then(PbValue::as_u64));
        assert_eq!(
            Some(b"channel-abc".as_slice()),
            m.get(&2).and_then(PbValue::as_bytes)
        );
        assert_eq!(2, m.get(&4).and_then(PbValue::as_bytes).unwrap().len());
    }

    #[test]
    fn varint_multi_byte() {
        assert_eq!(vec![0xac, 0x02], varint(300));
    }
}
