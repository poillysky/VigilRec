//! 冷热分层执行链（`12-L3.5磁盘生命周期` §9.4）。
//!
//! 决策在 `vigilrec_capture::tiering::plan_tiering`（纯函数、13 个测试），
//! 这里只做四件带 IO 的事：读成品表 → 探冷区空间 → 搬 → 改 DB 路径。
//!
//! # 为什么「搬一个改一个」而不是批量改
//!
//! 中途崩溃时，已搬完的那部分必须自洽：文件在冷区、DB 也指冷区。如果先把
//! 整批文件搬完再统一改 DB，崩溃点之后的所有记录都会指向已经不存在的热区
//! 路径——面板上那些成品全部变成「文件已不在磁盘上」，而文件其实好好躺在
//! 冷区里。搬一个改一个的代价只是多几次事务。

use std::path::PathBuf;
use std::sync::Arc;

use vigilrec_capture::tiering::{cold_path, plan_tiering, TierCandidate, TierPlan};
use vigilrec_capture::PlaceError;

/// 单轮最多迁多少个。
///
/// 不设上限时首次开启（热区里堆了几千个老片）会在一个 tick 里连搬几千次，
/// 期间 tokio 的阻塞池被占满、录制侧的 `spawn_blocking` 排不上队。
/// 200 个按每个 500MB 算是 100GB，够一轮腾出可观空间，也让每轮耗时可预期。
pub const TIER_BATCH: usize = 200;

/// 迁移结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TierReport {
    /// 计划里的条数。
    pub planned: usize,
    /// 成功迁移条数。
    pub moved: usize,
    /// 成功迁移字节数。
    pub bytes: u64,
    /// 失败条数。
    pub failed: usize,
    /// 因冷区空间不足整批放弃。
    pub blocked_by_space: bool,
    /// 失败详情（最多留前若干条，避免报告里堆几千行）。
    pub errors: Vec<String>,
}

impl TierReport {
    /// 是否有实际动作。
    pub fn touched_anything(&self) -> bool {
        self.moved > 0
    }

    /// 是否有问题需要上报。
    pub fn has_problems(&self) -> bool {
        self.failed > 0 || self.blocked_by_space
    }
}

/// 从成品记录投影出候选（**只取热区内、存在、在归档根之下的**）。
///
/// 三条过滤各有理由：
/// - **在热区之外**：已经在冷区（或用户手工挪到 NAS）的成品不该被反复
///   「迁移」，否则每次都在算 `strip_prefix` 失败后跳过，白扫一遍。
/// - **文件不存在**：DB 有记录、盘上没文件是 retention 或手工删的残留，
///   迁不了也不该报错——那是另一条链（`janitor`）的活。
/// - **路径不在归档根之下**：`cold_path` 会返回 `None`，提前过滤掉。
pub fn candidates_from(
    artifacts: &[vigilrec_state::ArtifactRecord],
    hot_root: &std::path::Path,
) -> Vec<TierCandidate> {
    artifacts
        .iter()
        .filter(|a| !a.path.is_empty())
        .filter_map(|a| {
            let path = PathBuf::from(&a.path);
            if !path.starts_with(hot_root) {
                return None;
            }
            if !path.exists() {
                return None;
            }
            Some(TierCandidate::new(
                a.id.clone(),
                path,
                a.size_bytes,
                a.created_at,
                a.suspect,
            ))
        })
        .collect()
}

/// 探冷区所在盘的剩余空间。
///
/// 冷区根首次配置时往往还不存在，`probe_disk` 会逐级向上找最近存在的祖先
/// （`vigilrec_state::disk::nearest_existing`），所以这里不用先建目录。
/// 探不到返回 `None`：`plan_tiering` 把 `None` 当「不检查空间」，
/// 探针失效时宁可迁也不要因为一个探针把整个功能停掉。
pub fn probe_cold_space(cold_root: &std::path::Path) -> Option<u64> {
    vigilrec_state::disk::probe_disk(cold_root)
        .ok()
        .map(|s| s.available)
}

/// 跑一轮迁移。
///
/// `hot_root` 是归档根（`Layout::archive()`），`cold_root` 是冷区根。
/// 返回的报告交给调用方决定怎么记日志/告警。
pub fn run_once(
    repo: &Arc<vigilrec_state::Repo>,
    hot_root: &std::path::Path,
    cold_root: &std::path::Path,
    hot_span_ms: i64,
    cold_min_free: u64,
    now_ms: i64,
) -> Result<TierReport, String> {
    let artifacts = repo
        .list_artifacts()
        .map_err(|e| format!("读成品表失败：{e}"))?;
    let candidates = candidates_from(&artifacts, hot_root);
    let available = probe_cold_space(cold_root);
    let plan = plan_tiering(
        &candidates,
        now_ms,
        hot_span_ms,
        available,
        cold_min_free,
        TIER_BATCH,
    );
    execute(repo, hot_root, cold_root, &plan)
}

/// 按计划执行（与 [`run_once`] 分开：计划可以单独构造、单独测试）。
pub fn execute(
    repo: &Arc<vigilrec_state::Repo>,
    hot_root: &std::path::Path,
    cold_root: &std::path::Path,
    plan: &TierPlan,
) -> Result<TierReport, String> {
    let mut report = TierReport {
        planned: plan.len(),
        blocked_by_space: plan.blocked_by_space,
        ..Default::default()
    };
    if plan.is_empty() {
        return Ok(report);
    }
    std::fs::create_dir_all(cold_root).map_err(|e| format!("建冷区目录失败：{e}"))?;

    for cand in &plan.items {
        let Some(dest) = cold_path(hot_root, cold_root, &cand.path) else {
            report.failed += 1;
            push_error(
                &mut report,
                format!("{} 不在热区根之下，跳过", cand.path.display()),
            );
            continue;
        };
        match vigilrec_capture::place(&cand.path, &dest) {
            Ok(placed) => {
                // 先改 DB 再算成功：`place` 只保证文件到位，DB 不改就是
                // 「文件在冷区、记录指热区」，前端点开就是 404。
                let new_path = placed.dest.to_string_lossy().to_string();
                let updated = repo
                    .get_artifact(&cand.id)
                    .map_err(|e| format!("读成品失败：{e}"))
                    .and_then(|found| found.ok_or_else(|| format!("成品记录已消失：{}", cand.id)))
                    .and_then(|mut rec| {
                        rec.path = new_path;
                        rec.size_bytes = placed.bytes;
                        repo.put_artifact(&rec)
                            .map_err(|e| format!("写成品失败：{e}"))
                    });
                match updated {
                    Ok(()) => {
                        // `.idx` 是同一场会话的分片索引，跟着媒体一起走：留在
                        // 热区会变成孤儿（janitor 当碎片清掉），而归档合并要靠
                        // 它判断 tfdt 是否连续，丢了就只能整段重封。
                        let hot_idx = cand.path.with_extension("idx");
                        if hot_idx.exists() {
                            let cold_idx = placed.dest.with_extension("idx");
                            if let Err(e) = vigilrec_capture::place(&hot_idx, &cold_idx) {
                                push_error(
                                    &mut report,
                                    format!("{} 索引未迁移：{e}", hot_idx.display()),
                                );
                            }
                        }
                        report.moved += 1;
                        report.bytes = report.bytes.saturating_add(placed.bytes);
                    }
                    Err(e) => {
                        // 文件已经搬到冷区了，DB 没改成——把它搬回去，
                        // 让「文件在冷区、记录指热区」这个中间态不留下。
                        let _ = vigilrec_capture::place(&placed.dest, &cand.path);
                        report.failed += 1;
                        push_error(&mut report, format!("{}：{e}", cand.path.display()));
                    }
                }
            }
            Err(e) => {
                report.failed += 1;
                push_error(
                    &mut report,
                    format!("{}：{}", cand.path.display(), place_reason(&e)),
                );
            }
        }
    }
    Ok(report)
}

/// 迁移失败原因（`PlaceError` 没有 `Display`，这里给一段人话）。
fn place_reason(e: &PlaceError) -> String {
    match e {
        PlaceError::Missing(p) => format!("源文件不存在：{}", p.display()),
        PlaceError::Io { op, path, source } => {
            format!("{op} 失败（{}）：{source}", path.display())
        }
        PlaceError::SizeMismatch { expected, actual } => {
            format!("复制后大小不符：期望 {expected} 实际 {actual}")
        }
    }
}

fn push_error(report: &mut TierReport, msg: String) {
    // 只留前 20 条：失败 200 条时全存下来会把日志和事件表撑爆，
    // 而前 20 条足够看出是哪类问题（权限/空间/路径）。
    const MAX: usize = 20;
    if report.errors.len() < MAX {
        report.errors.push(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vigilrec_state::ArtifactRecord;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vigilrec-tier-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("测试前置条件");
        d
    }

    fn artifact(id: &str, path: PathBuf, created_at: i64) -> ArtifactRecord {
        ArtifactRecord {
            id: id.to_string(),
            session_id: 1,
            room_id: "r".into(),
            path: path.to_string_lossy().to_string(),
            size_bytes: 10,
            duration_ms: 1_000,
            container: "mp4".into(),
            verified: true,
            suspect: false,
            created_at,
            post_tasks: Vec::new(),
            source_sessions: vec![1],
        }
    }

    #[test]
    fn candidates_skip_paths_outside_and_missing() {
        let hot = tmp_dir("hot-a");
        let inside = hot.join("p/h/d/a.mp4");
        std::fs::create_dir_all(inside.parent().expect("有父目录")).expect("测试前置条件");
        std::fs::write(&inside, b"x").expect("测试前置条件");
        let arts = vec![
            artifact("in", inside.clone(), 1),
            artifact("out", PathBuf::from("/elsewhere/a.mp4"), 1),
            artifact("gone", hot.join("p/h/d/missing.mp4"), 1),
        ];
        let got = candidates_from(&arts, &hot);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "in");
    }

    #[test]
    fn execute_moves_file_and_updates_db() {
        let hot = tmp_dir("hot-b");
        let cold = tmp_dir("cold-b");
        let src = hot.join("generic/stream/20260101/a.mp4");
        std::fs::create_dir_all(src.parent().expect("有父目录")).expect("测试前置条件");
        std::fs::write(&src, b"hello").expect("测试前置条件");

        let repo = Arc::new(vigilrec_state::Repo::open(hot.join("state.redb")).expect("开库"));
        repo.put_artifact(&artifact("a1", src.clone(), 1))
            .expect("测试前置条件");

        let plan = TierPlan {
            items: vec![TierCandidate::new("a1", src.clone(), 5, 1, false)],
            bytes: 5,
            blocked_by_space: false,
            cold_available: None,
        };
        let report = execute(&repo, &hot, &cold, &plan).expect("测试前置条件");
        assert_eq!(report.moved, 1);
        assert_eq!(report.failed, 0);
        assert!(!src.exists());
        let dest = cold.join("generic/stream/20260101/a.mp4");
        assert!(dest.exists());
        let rec = repo
            .get_artifact("a1")
            .expect("读成品")
            .expect("测试前置条件");
        assert_eq!(rec.path, dest.to_string_lossy().to_string());
    }

    #[test]
    fn missing_source_is_reported_not_fatal() {
        let hot = tmp_dir("hot-c");
        let cold = tmp_dir("cold-c");
        let repo = Arc::new(vigilrec_state::Repo::open(hot.join("state.redb")).expect("开库"));
        let src = hot.join("p/h/d/gone.mp4");
        let plan = TierPlan {
            items: vec![TierCandidate::new("x", src, 5, 1, false)],
            bytes: 5,
            blocked_by_space: false,
            cold_available: None,
        };
        let report = execute(&repo, &hot, &cold, &plan).expect("测试前置条件");
        assert_eq!(report.moved, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(report.errors.len(), 1);
    }

    #[test]
    fn blocked_plan_does_nothing() {
        let hot = tmp_dir("hot-d");
        let cold = tmp_dir("cold-d");
        let repo = Arc::new(vigilrec_state::Repo::open(hot.join("state.redb")).expect("开库"));
        let plan = TierPlan {
            items: Vec::new(),
            bytes: 0,
            blocked_by_space: true,
            cold_available: Some(1),
        };
        let report = execute(&repo, &hot, &cold, &plan).expect("测试前置条件");
        assert!(report.blocked_by_space);
        assert_eq!(report.moved, 0);
    }

    #[test]
    fn run_once_respects_the_hot_span() {
        let hot = tmp_dir("hot-e");
        let cold = tmp_dir("cold-e");
        let src = hot.join("generic/h/20260101/a.mp4");
        std::fs::create_dir_all(src.parent().expect("有父目录")).expect("测试前置条件");
        std::fs::write(&src, b"data").expect("测试前置条件");
        let repo = Arc::new(vigilrec_state::Repo::open(hot.join("state.redb")).expect("开库"));
        let now = 100 * 24 * 60 * 60 * 1000;
        // 刚创建 → 不迁
        repo.put_artifact(&artifact("fresh", src.clone(), now - 1_000))
            .expect("测试前置条件");
        let report =
            run_once(&repo, &hot, &cold, 7 * 24 * 3_600_000, 0, now).expect("测试前置条件");
        assert_eq!(report.moved, 0);
        assert!(src.exists());
    }
}
