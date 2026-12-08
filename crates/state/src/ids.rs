//! 稳定 id 生成（`docs/1-架构/04-数据模型与API契约.md` §2.6）。
//!
//! # 三类 id，三种生成方式
//!
//! | 对象 | 形态 | 生成方式 | 为什么 |
//! |---|---|---|---|
//! | `Room.id` | 32 位 hex | `blake3(归一化 live_url)` 前 16 字节 | 房间身份由 URL 决定；重启、改配置、换机器都必须是同一个 id，否则历史会话全成孤儿 |
//! | `Session.id` | `u64` | redb 自增序列 | 会话是「库里的行」，用库的自增能保证唯一且单调，不需要额外去重 |
//! | `Artifact.id` / `Task.id` | `{ms}-{6 hex}` | 时间戳 + 进程内计数器派生的短随机 | 需要**可排序**（列表按时间倒序）且**不撞**（同一毫秒内可能连开几个任务） |
//!
//! # 为什么不用 UUID v4
//!
//! v4 不可排序。列表页要按创建时间倒序，用 v4 就得再存一列时间戳并建索引；
//! 而「毫秒时间戳 + 短随机」本身就近似单调，字符串排序≈时间排序，省一列索引。
//! 也不是 v7——v7 的 128 位里 74 位是随机数，对「本机单进程、每秒几十个 id」
//! 这个量级纯属浪费，短 id 在日志和 URL 里还更好读。
//!
//! # 为什么随机部分用计数器而不是 `rand`
//!
//! 同一个进程内不可能有两个 id 在同一毫秒内取到同一个计数器值（`fetch_add`），
//! 因此**同进程零碰撞**是构造性保证的。跨进程（两个 vigilrecd 同时写一个库）
//! 不是支持的部署形态——redb 本身就是单写者。引 `rand` 只会让「同毫秒碰撞」
//! 从「不可能」变成「约 1/1600 万」，还要多一个依赖。

use std::sync::atomic::{AtomicU64, Ordering};

/// 短随机部分的位宽（`0..=0xFF_FFFF`，6 位十六进制）。
pub const SHORT_RAND_BITS: u32 = 24;

/// 短随机掩码。
pub const SHORT_RAND_MASK: u64 = (1 << SHORT_RAND_BITS) - 1;

/// id 里时间戳与随机段的分隔符。
pub const ID_SEPARATOR: char = '-';

/// 进程内单调计数器。
static SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成一个「时间戳 + 短随机」id。
///
/// 形如 `1735689600123-a3f01c`。时间戳在前保证字符串序≈时间序；
/// 随机段取自进程内计数器，同毫秒连续调用绝不重复。
pub fn time_id(now_ms: i64) -> String {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    // 混入 pid 的低位：两个进程写同一个库虽然不支持，但真发生时
    // 至少不会因为「计数器都从 0 开始」而在同一毫秒内撞车。
    let pid = u64::from(std::process::id());
    let rand = (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(13)) & SHORT_RAND_MASK;
    let ms = if now_ms < 0 { 0 } else { now_ms as u64 };
    format!("{ms:013}{ID_SEPARATOR}{rand:06x}")
}

/// 生成成品 id。
pub fn artifact_id(now_ms: i64) -> String {
    time_id(now_ms)
}

/// 生成后处理任务 id。
///
/// 与成品 id 共用同一个计数器：两者会同时出现在 `/api/artifacts` 与
/// `/api/tasks` 的 URL 里，共用一个序号空间可以让人一眼看出「谁先谁后」。
pub fn task_id(now_ms: i64) -> String {
    time_id(now_ms)
}

/// 从 id 里取回毫秒时间戳。
///
/// 解析失败返 `None` 而不是 0：0 会被排序当成「1970 年」排到最末，
/// 于是一条格式坏掉的记录会静默沉底，看起来像「数据丢了」。
pub fn timestamp_of(id: &str) -> Option<i64> {
    // 必须有分隔符：裸的 13 位数字（比如某个纯数字的旧主键）不是我们的 id，
    // 当成 id 会把一串别的东西误解释成时间戳。
    let (head, _) = id.split_once(ID_SEPARATOR)?;
    if head.len() != 13 || !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse::<i64>().ok()
}

/// id 形态是否合法（`{13 位数字}-{6 位十六进制}`）。
pub fn is_valid_id(id: &str) -> bool {
    let Some((head, tail)) = id.split_once(ID_SEPARATOR) else {
        return false;
    };
    head.len() == 13
        && head.bytes().all(|b| b.is_ascii_digit())
        && tail.len() == 6
        && tail.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 把 `Session.id`（`u64`）渲染成对外字符串。
///
/// 库里存 `u64`、API 出字符串：前端只把它当不透明主键，字符串形态在
/// JS 里不会因为超过 `2^53` 而丢精度（当前量级远没到，但换成字符串是零成本的保险）。
pub fn session_id_text(id: u64) -> String {
    id.to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn time_id_is_sortable_and_parsable() {
        let a = time_id(1_735_689_600_123);
        let b = time_id(1_735_689_600_124);
        assert!(a < b, "{a} 应排在 {b} 前");
        assert_eq!(timestamp_of(&a), Some(1_735_689_600_123));
        assert_eq!(timestamp_of(&b), Some(1_735_689_600_124));
    }

    #[test]
    fn same_millisecond_never_collides() {
        let ids: Vec<String> = (0..2000).map(|_| time_id(1_735_689_600_000)).collect();
        let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "同毫秒内出现重复 id");
    }

    #[test]
    fn id_shape_is_documented() {
        let id = artifact_id(1_735_689_600_123);
        assert_eq!(id.len(), 13 + 1 + 6, "{id}");
        assert!(is_valid_id(&id), "{id}");
        assert!(!is_valid_id("1735689600123"), "缺随机段");
        assert!(!is_valid_id("173568960012-abcdef"), "时间戳位数不对");
        assert!(!is_valid_id("1735689600123-abcde"), "随机段位数不对");
        assert!(!is_valid_id("1735689600123-abcdef0"), "随机段过长");
        assert!(!is_valid_id("1735689600123-zzzzzz"), "非十六进制");
    }

    #[test]
    fn negative_timestamp_is_clamped() {
        let id = time_id(-5);
        assert_eq!(timestamp_of(&id), Some(0));
        assert!(is_valid_id(&id));
    }

    #[test]
    fn broken_id_has_no_timestamp() {
        assert_eq!(timestamp_of("not-an-id"), None);
        assert_eq!(timestamp_of(""), None);
        assert_eq!(timestamp_of("1735689600123"), None);
    }

    #[test]
    fn artifact_and_task_ids_share_one_sequence() {
        let a = artifact_id(1_000);
        let t = task_id(1_000);
        assert_ne!(a, t);
        assert!(is_valid_id(&a) && is_valid_id(&t));
    }

    #[test]
    fn session_id_renders_as_decimal_text() {
        assert_eq!(session_id_text(0), "0");
        assert_eq!(session_id_text(u64::MAX), u64::MAX.to_string());
    }
}
