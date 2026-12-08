//! 冷热分层（`12-L3.5磁盘生命周期` §9.4）：成品超 N 天从热区迁到冷区。
//!
//! 为什么单独一个模块：迁移涉及「选谁迁 → 迁 → 改 DB 路径 → 清空目录」四步，
//! 其中只有「选谁迁」是纯决策（可以离线单测、能穷举边界），后三步全是 IO。
//! 混在一起会让「天数算错了」和「盘满了」用同一种失败表现——都是「没迁成」。
//!
//! # 四条硬约束
//!
//! 1. **只迁已归档成品**（`ArtifactRecord`），绝不碰 staging。staging 里是
//!    在录会话的分片，搬走等于把正在写的文件从写线程脚下抽走。
//! 2. **按 `created_at` 判天数，不按 mtime**。mtime 会被后处理（抽帧/生成
//!    字幕/重封装）刷新，用 mtime 会让「今天刚跑过后处理的三个月老片」永远
//!    迁不出去。
//! 3. **`suspect` 成品优先迁**：可疑片最可能先被 retention 删掉，先挪到冷区
//!    能让热盘尽快腾出空间，且冷区空间更便宜。
//! 4. **冷区空间闸门是整批判断，不是逐条**：迁到一半没空间会留下「文件在
//!    冷区、DB 还指热区」的中间态，比整批不迁更糟。
//!
//! 迁移本身用 [`crate::finalize::place`]：同设备 `rename`，跨设备自动降级为
//! 「复制到 tmp → fsync → 校验大小 → rename → 删源」，**中途失败不删源**。

use std::path::{Path, PathBuf};

/// 一个待迁移候选（已从成品记录投影出来的纯数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierCandidate {
    /// 成品 id。
    pub id: String,
    /// 当前（热区）绝对路径。
    pub path: PathBuf,
    /// 字节数。
    pub bytes: u64,
    /// 创建时间（毫秒）。
    pub created_at: i64,
    /// 是否被质量校验标记可疑。
    pub suspect: bool,
}

impl TierCandidate {
    /// 新建候选。
    pub fn new(
        id: impl Into<String>,
        path: impl Into<PathBuf>,
        bytes: u64,
        created_at: i64,
        suspect: bool,
    ) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            bytes,
            created_at,
            suspect,
        }
    }
}

/// 一次迁移计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierPlan {
    /// 要迁的候选（已排好序：可疑优先，然后越旧越前）。
    pub items: Vec<TierCandidate>,
    /// 整批字节数。
    pub bytes: u64,
    /// 因冷区空间不足被整批放弃时为 `true`（`items` 同时为空）。
    pub blocked_by_space: bool,
    /// 冷区可用字节（`None` = 没检查）。
    pub cold_available: Option<u64>,
}

impl TierPlan {
    /// 是否有活要干。
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 条数。
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

/// 从候选里算出这一轮该迁谁（**纯函数**，不碰文件系统）。
///
/// - `now_ms`：当前时间。
/// - `hot_span_ms`：热区保留时长（`TieringConfig::hot_span_ms`）。
/// - `cold_available`：冷区剩余字节（`None` = 不检查）。
/// - `cold_min_free`：冷区必须保留的余量（`TieringConfig::min_free_bytes`）。
/// - `batch`：单轮上限（0 = 不限）。批量小一点让每轮耗时可控，也给
///   「迁到一半发现不对」留刹车空间。
///
/// 判空间用 `cold_available >= cold_min_free + 本批总字节`：留的是**整批**
/// 余量而不是逐条，因为逐条检查时前面几条已经把空间吃掉，最后一条才会
/// 被拒——那时前几条已经迁完，正是最难回滚的中间态。
pub fn plan_tiering(
    candidates: &[TierCandidate],
    now_ms: i64,
    hot_span_ms: i64,
    cold_available: Option<u64>,
    cold_min_free: u64,
    batch: usize,
) -> TierPlan {
    let mut plan = TierPlan {
        cold_available,
        ..Default::default()
    };
    if hot_span_ms <= 0 {
        return plan;
    }
    let cutoff = now_ms.saturating_sub(hot_span_ms);

    // 到期的才算候选。`created_at` 非正数直接跳过：那是「时间未知」，
    // 按 1970 算会把所有这类记录一次性全迁走，而它们可能刚刚生成。
    let mut due: Vec<&TierCandidate> = candidates
        .iter()
        .filter(|c| c.created_at > 0 && c.created_at < cutoff)
        .collect();
    if due.is_empty() {
        return plan;
    }

    // 可疑优先，然后越旧越前。排序稳定：同 (suspect, created_at) 按 id，
    // 保证同一批输入每次算出同样的顺序（重跑可复现）。
    due.sort_by(|a, b| {
        b.suspect
            .cmp(&a.suspect)
            .then(a.created_at.cmp(&b.created_at))
            .then(a.id.cmp(&b.id))
    });

    let limit = if batch == 0 { due.len() } else { batch };
    let mut chosen: Vec<TierCandidate> = Vec::with_capacity(limit.min(due.len()));
    let mut total = 0u64;
    for c in due {
        if chosen.len() >= limit {
            break;
        }
        chosen.push(c.clone());
        total = total.saturating_add(c.bytes);
    }

    // 空间闸门：整批判断。
    if let Some(avail) = cold_available {
        if avail < cold_min_free.saturating_add(total) {
            plan.blocked_by_space = true;
            return plan;
        }
    }

    plan.bytes = total;
    plan.items = chosen;
    plan
}

/// 算出冷区目标路径：`cold_root` + 热区相对 `hot_root` 的路径。
///
/// **保留 `{platform}/{host}/{date}/` 结构**。扁平化成
/// `cold/<文件名>` 会把不同平台的同名主播撞在一起——`place` 的 `unique_dest`
/// 会加 `-1` 后缀，DB 路径跟着变，前端按房间浏览时找不到自己的文件。
///
/// 路径不在 `hot_root` 之下时返回 `None`：那说明成品被手工挪到了别处，
/// 这时候按「相对路径」算会拼出一个莫名其妙的嵌套目录，不如跳过让运维看见。
pub fn cold_path(hot_root: &Path, cold_root: &Path, media: &Path) -> Option<PathBuf> {
    let rel = media.strip_prefix(hot_root).ok()?;
    // 相对路径必须是纯正常分量：`..` 会让目标跳出冷区根。
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(cold_root.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn cand(id: &str, created_at: i64, bytes: u64, suspect: bool) -> TierCandidate {
        TierCandidate::new(id, format!("/hot/{id}.mp4"), bytes, created_at, suspect)
    }

    #[test]
    fn nothing_is_due_before_the_span() {
        let now = 100 * DAY;
        let items = vec![cand("a", now - DAY, 100, false)];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert!(plan.is_empty());
    }

    #[test]
    fn old_items_are_selected() {
        let now = 100 * DAY;
        let items = vec![
            cand("new", now - DAY, 100, false),
            cand("old", now - 30 * DAY, 200, false),
        ];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.items[0].id, "old");
        assert_eq!(plan.bytes, 200);
    }

    #[test]
    fn suspect_items_go_first() {
        let now = 100 * DAY;
        let items = vec![
            cand("plain", now - 30 * DAY, 100, false),
            cand("susp", now - 8 * DAY, 100, true),
        ];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert_eq!(plan.items[0].id, "susp");
        assert_eq!(plan.items[1].id, "plain");
    }

    #[test]
    fn oldest_goes_first_within_the_same_priority() {
        let now = 100 * DAY;
        let items = vec![
            cand("b", now - 10 * DAY, 1, false),
            cand("a", now - 40 * DAY, 1, false),
        ];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert_eq!(plan.items[0].id, "a");
        assert_eq!(plan.items[1].id, "b");
    }

    #[test]
    fn batch_limits_the_round() {
        let now = 100 * DAY;
        let items: Vec<TierCandidate> = (0..10)
            .map(|i| cand(&format!("c{i}"), now - 30 * DAY, 10, false))
            .collect();
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 3);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan.bytes, 30);
    }

    #[test]
    fn unknown_created_at_is_skipped() {
        let now = 100 * DAY;
        let items = vec![cand("zero", 0, 100, false), cand("neg", -5, 100, false)];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert!(plan.is_empty());
    }

    #[test]
    fn disabled_span_moves_nothing() {
        let now = 100 * DAY;
        let items = vec![cand("a", 1, 100, false)];
        let plan = plan_tiering(&items, now, 0, None, 0, 0);
        assert!(plan.is_empty());
    }

    #[test]
    fn space_gate_is_all_or_nothing() {
        let now = 100 * DAY;
        let items = vec![
            cand("a", now - 30 * DAY, 1_000, false),
            cand("b", now - 30 * DAY, 1_000, false),
        ];
        // 余量 500 + 本批 2000 = 2500 > 可用 2000 → 整批放弃
        let plan = plan_tiering(&items, now, 7 * DAY, Some(2_000), 500, 0);
        assert!(plan.blocked_by_space);
        assert!(plan.is_empty());
        assert_eq!(plan.cold_available, Some(2_000));
    }

    #[test]
    fn space_gate_passes_with_enough_room() {
        let now = 100 * DAY;
        let items = vec![cand("a", now - 30 * DAY, 1_000, false)];
        let plan = plan_tiering(&items, now, 7 * DAY, Some(2_000), 500, 0);
        assert!(!plan.blocked_by_space);
        assert_eq!(plan.len(), 1);
    }

    #[test]
    fn space_gate_can_be_disabled() {
        let now = 100 * DAY;
        let items = vec![cand("a", now - 30 * DAY, 1_000_000, false)];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 999_999, 0);
        assert_eq!(plan.len(), 1);
    }

    #[test]
    fn cold_path_keeps_the_tree_shape() {
        let hot = Path::new("/hot/archive");
        let cold = Path::new("/cold");
        let media = Path::new("/hot/archive/generic/stream/20261205/a.mp4");
        let got = cold_path(hot, cold, media).expect("冷区路径应可算出");
        assert_eq!(got, PathBuf::from("/cold/generic/stream/20261205/a.mp4"));
    }

    #[test]
    fn cold_path_rejects_outside_and_dotted_paths() {
        let hot = Path::new("/hot/archive");
        let cold = Path::new("/cold");
        assert!(cold_path(hot, cold, Path::new("/elsewhere/a.mp4")).is_none());
        assert!(cold_path(hot, cold, Path::new("/hot/archive/../escape.mp4")).is_none());
    }

    #[test]
    fn created_at_exactly_at_the_cutoff_stays_hot() {
        // 边界取「严格小于」：正好 N 天的成品还在热区。
        let now = 100 * DAY;
        let items = vec![cand("edge", now - 7 * DAY, 100, false)];
        let plan = plan_tiering(&items, now, 7 * DAY, None, 0, 0);
        assert!(plan.is_empty());
    }
}
