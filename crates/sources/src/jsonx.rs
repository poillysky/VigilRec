//! JSON 宽容取值（C7）。
//!
//! 平台接口同一字段常在不同端点/不同版本里类型不一致（`1` vs `"1"`、
//! `true` vs `1`）。每个适配器各写一遍 match 既重复又容易漏一种。
//! 这里只做「取值」：取不到返回 `None`，是否回落 0/空串由调用方决定。

use serde_json::Value;

/// 取整数：`Number` 直接取、`String` 去空白后解析、`Bool` 转 0/1。
pub fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// 取字符串：字符串原样、数字按整数/浮点渲染、`true`/`false` 转 `"1"`/`"0"`。
pub fn as_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                if f == f.trunc() {
                    (f as i64).to_string()
                } else {
                    f.to_string()
                }
            } else {
                String::new()
            }
        }
        Some(Value::Bool(b)) => {
            if *b {
                "1".into()
            } else {
                "0".into()
            }
        }
        Some(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn int_accepts_number_and_string() {
        assert_eq!(as_i64(Some(&json!(42))), Some(42));
        assert_eq!(as_i64(Some(&json!("42"))), Some(42));
        assert_eq!(as_i64(Some(&json!(true))), Some(1));
        assert_eq!(as_i64(Some(&json!("x"))), None);
        assert_eq!(as_i64(None), None);
    }

    #[test]
    fn string_accepts_all_scalars() {
        assert_eq!(as_string(Some(&json!("abc"))), "abc");
        assert_eq!(as_string(Some(&json!(123))), "123");
        assert_eq!(as_string(Some(&json!(true))), "1");
        assert_eq!(as_string(Some(&json!(false))), "0");
        assert_eq!(as_string(None), "");
        assert_eq!(as_string(Some(&json!(null))), "");
    }
}
