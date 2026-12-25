//! 域磁盘生命周期循环（`docs/2-分层设计/12-L3.5磁盘生命周期.md` §9.1–§9.3）。
//!
//! # 为什么需要这个循环
//!
//! [`vigilrec_capture::LifecycleSet`] 只是「探盘 → 判水位 → 按需清扫」的纯策略，
//! 它不认识状态库、不会自己按周期醒来。没有本模块，它永远不会被调用：磁盘满了
//! 没人清扫、留存策略永不执行、域水位永远是「没 tick 过」。
//!
//! # 为什么按域给引用集合
//!
//! `janitor::sweep_staging` 的判据是「日期目录下没有任何文件被引用 → 无主」。
//! 若把全部域的会话路径塞进同一个集合，A 域的目录会因为「集合里有 B 域的文件」
//! 而看着有主，永远清不掉；反过来传空集合会把所有目录当无主清光。所以按
//! `SessionRecord.profile` 分流，一域一份。
//!
//! # 读不到会话表时只探盘不清扫
//!
//! 这是本模块唯一的安全底线。`sweep_staging` 对「集合里没有」的目录只做
//! 宽限期判断，过了宽限期就删——所以**任何「凑合一个集合」的做法都等于误删**，
//! 哨兵路径也不例外（它同样匹配不上真实文件）。读库失败时退化成
//! [`vigilrec_capture::LifecycleSet::probe_all`]：水位照判（该停录就停录），
//! 但这一轮一个字节都不删。
//!
//! # 为什么不在这里停录制
//!
//! 停新录制由调度器判 `archive_stopped()`、开录侧按 `disk_low_at(root)` 完成；已在录的房间让它
//! 自然收尾——中途掐断会丢掉正在写的分片，而水位告警本来就是「先别开新的」，
//! 不是「把在跑的也砍了」。

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vigilrec_capture::{CancelFlag, LifecycleSet, TickReport, DEFAULT_SWEEP_INTERVAL_MS};
use vigilrec_notify::event::AlertKind;
use vigilrec_state::models::{SessionRecord, SessionStatus};

use crate::wiring::Wired;

/// 探盘间隔：`DEFAULT_SWEEP_INTERVAL_MS` 只决定**要不要扫**，判水位要更勤——
/// 否则一个盘在两次清扫之间填满，调度器会继续放行新录制。
pub const PROBE_INTERVAL_MS: i64 = 10_000;

/// 全部会话的媒体路径集合（已归一），**不按 profile/域过滤**。
///
/// 不能按域拆引用集合：多域（`profiles.*`）经常 shared 同一个 staging 根
/// （`storage_root` 为空时都落到全局 `output.staging`），而 `sweep_staging`
/// 会扫描整个根。按域过滤会让先清扫的域（如字母序的 `amateurtv`）把其它域
/// 正在录 / 待合并的分片当成无主目录删掉。引用集合按物理路径保护，天然跨域；
/// 每个域仍只清扫自己的根目录，所以共享根也安全。
pub fn referenced_all(sessions: &[SessionRecord]) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    for s in sessions {
        // `Failed` 是已隔离判死的废片（缺音轨 / 0 字节等）：不能把它的路径放进
        // 引用集，否则 janitor 会永远保护这些死文件，staging 清不干净。
        if s.status == SessionStatus::Failed || s.media_path.trim().is_empty() {
            continue;
        }
        let media = std::path::Path::new(&s.media_path);
        out.insert(vigilrec_capture::normalize(media));
        // 在录会话：把它所在目录下**现存的所有文件**一并当有主。
        //
        // 切片轮转/改名存在一个窗口：新 part 已经落盘开始写，但台账里的
        // `media_path` 还没更新（`open_session` 之后、`update_session` 之前）。
        // 只按 `media_path` 比对会把这个日期目录判成无主，宽限期一过整目录
        // 连同正在写的分片一起删掉。显式并入整目录即可消除该窗口。
        if s.status == SessionStatus::Recording {
            let Some(dir) = media.parent() else {
                continue;
            };
            insert_dir_tree(dir, &mut out);
        }
    }
    out
}

/// 递归把目录下的全部条目并入引用集（含隐藏工作子目录，如直链分块的 `.direct/*.part`）。
fn insert_dir_tree(dir: &std::path::Path, out: &mut HashSet<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        out.insert(vigilrec_capture::normalize(&p));
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            insert_dir_tree(&p, out);
        }
    }
}

/// 跑一轮：有会话表就「探盘 + 按需清扫」，读不到就只探盘。
///
/// 所有域拿到同一份全量引用集合：多个域共享 staging/archive 根时必须这样，
/// 否则任一域都会把别域的未引用文件当无主清掉。
pub fn tick_once(
    lifecycle: &mut LifecycleSet,
    sessions: Option<&[SessionRecord]>,
    now_ms: i64,
) -> Vec<TickReport> {
    match sessions {
        Some(list) => {
            let refs = referenced_all(list);
            lifecycle.tick_all(now_ms, false, |_| refs.clone())
        }
        None => lifecycle.probe_all(),
    }
}

/// 生命周期主循环。取消后立即返回。
pub async fn run(wired: Arc<Wired>, cancel: CancelFlag) {
    let interval = Duration::from_millis(u64::try_from(PROBE_INTERVAL_MS).unwrap_or(10_000));
    tracing::info!(
        probe_ms = PROBE_INTERVAL_MS,
        sweep_ms = DEFAULT_SWEEP_INTERVAL_MS,
        domains = wired.state.lifecycle.lock().len(),
        "磁盘生命周期循环已启动"
    );
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
        // 会话表在锁外读：`list_sessions` 要过 redb，别攥着 lifecycle 的锁做 IO。
        let sessions = match wired.repo.list_sessions() {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, "读会话表失败，本轮只探水位不清扫");
                None
            }
        };
        let now = now_ms();
        let reports = {
            let mut guard = wired.state.lifecycle.lock();
            tick_once(&mut guard, sessions.as_deref(), now)
        };
        // 桥接给录制主循环：**按根**置低水位。一个存储根满只停落在这根上的
        // 房间；archive 是单根、全机共享，满了才全局停。
        let mut stopped_roots: BTreeSet<PathBuf> = BTreeSet::new();
        let mut archive_low = false;
        for r in &reports {
            if r.archive_level == vigilrec_state::disk::WaterLevel::Stop {
                archive_low = true;
            }
            for root in &r.staging_roots {
                if root.level == vigilrec_state::disk::WaterLevel::Stop {
                    stopped_roots.insert(root.root.clone());
                }
            }
        }
        wired.engine.set_disk_low(stopped_roots, archive_low);
        for r in &reports {
            if let Some(j) = &r.janitor {
                if j.touched_anything() {
                    tracing::info!(
                        domain = %r.domain,
                        staging_dirs = j.staging_dirs,
                        staging_bytes = j.staging_bytes,
                        fragments = j.fragments,
                        retained_out = j.retained_out,
                        empty_dirs = j.empty_dirs,
                        work_dirs = j.work_dirs,
                        work_bytes = j.work_bytes,
                        "磁盘清扫完成"
                    );
                }
            }
            for e in &r.errors {
                tracing::warn!(domain = %r.domain, error = %e, "磁盘生命周期告警");
                wired.engine.metrics.record_disk_error();
                wired.engine.alert(AlertKind::DiskError, &r.domain, e).await;
            }
            // 每一轮都要报一次水位：record_disk_level 内部有锁存去抖，
            // 只有 Ok↔Warn/Stop 翻转时才真的累加告警计数。
            wired
                .engine
                .metrics
                .record_disk_level(r.level.should_warn());
            if r.should_warn() {
                let detail = format!("域 {} 磁盘水位 {}", r.domain, r.level.as_str());
                wired
                    .engine
                    .alert(AlertKind::DiskLow, &r.domain, &detail)
                    .await;
            }
        }
    }
}

fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use vigilrec_capture::DomainLifecycle;
    use vigilrec_config::profile::RetentionPolicy;
    use vigilrec_state::disk::Watermark;
    use vigilrec_state::models::SessionStatus;

    fn session(id: u64, profile: Option<&str>, media: &str) -> SessionRecord {
        SessionRecord {
            id,
            room_id: "r1".into(),
            seq: id,
            run_id: id,
            part_no: 1,
            protocol: "hls".into(),
            platform: "stripchat".into(),
            host_name: "h".into(),
            profile: profile.map(str::to_string),
            started_at: 0,
            ended_at: None,
            status: SessionStatus::Recording,
            media_path: media.into(),
            index_path: String::new(),
            total_bytes: 0,
            segment_count: 0,
            missing_seqs: 0,
            gap_count: 0,
            artifact_id: None,
            merged_into: None,
            split_reason: None,
        }
    }

    fn lifecycle(dir: &std::path::Path, domain: &str, reserve: u64) -> DomainLifecycle {
        DomainLifecycle::new(
            domain,
            dir.join(domain).join("staging"),
            dir.join(domain).join("archive"),
            Watermark::new(15, 5, reserve),
            // 直接构造而不是 `JanitorConfig::new`：后者会把 `grace_sec <= 0`
            // 改写成默认 600s，测试里刚写的文件就会一直落在宽限期内。
            vigilrec_capture::JanitorConfig {
                grace_sec: 0,
                min_archive_bytes: 0,
                retention: RetentionPolicy::default(),
                reserve_bytes: 0,
                batch: vigilrec_capture::janitor::RETENTION_BATCH,
            },
        )
    }

    #[test]
    fn referenced_all_covers_every_domain() {
        let list = vec![
            session(1, Some("nsfw-adult"), "/d/nsfw/staging/a.flv"),
            session(2, Some("default"), "/d/fsw/staging/b.flv"),
            // 房间没写 profile 时 None 也必须保护，不能只归 default
            session(3, None, "/d/fsw/staging/c.flv"),
            session(4, Some("nsfw-adult"), "   "),
        ];
        let refs = referenced_all(&list);
        assert_eq!(refs.len(), 3, "空路径不算引用，其余跨域全部保留");
        for p in [
            "/d/nsfw/staging/a.flv",
            "/d/fsw/staging/b.flv",
            "/d/fsw/staging/c.flv",
        ] {
            assert!(
                refs.contains(&vigilrec_capture::normalize(std::path::Path::new(p))),
                "缺引用：{p}"
            );
        }
    }

    #[test]
    fn failed_session_media_not_referenced() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("dead.mp4");
        std::fs::write(&media, b"x").unwrap();
        let mut s = session(1, None, media.to_str().unwrap());
        s.status = SessionStatus::Failed;
        let refs = referenced_all(&[s]);
        assert!(refs.is_empty(), "Failed 废片不能被引用集保护：{refs:?}");
    }

    #[test]
    fn recording_session_protects_whole_dir() {
        // 轮转窗口：新 part 已落盘但台账还没更新（media_path 仍指旧 part），
        // 只按 media_path 比对会把整个日期目录判成无主。
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a-P01.hls");
        let next_part = dir.path().join("a-P02.hls");
        std::fs::write(&media, b"x").unwrap();
        std::fs::write(&next_part, b"y").unwrap();

        let list = vec![session(1, None, media.to_str().unwrap())];
        let refs = referenced_all(&list);
        assert!(refs.contains(&vigilrec_capture::normalize(&media)));
        assert!(
            refs.contains(&vigilrec_capture::normalize(&next_part)),
            "在录会话目录内的文件必须一并受保护"
        );
    }

    #[test]
    fn ended_session_only_protects_its_media() {
        // 已结束会话不再整目录兜底，否则目录里的残片永远清不掉。
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("a-P01.hls");
        let other = dir.path().join("a-P02.hls");
        std::fs::write(&media, b"x").unwrap();
        std::fs::write(&other, b"y").unwrap();

        let mut s = session(1, None, media.to_str().unwrap());
        s.status = SessionStatus::Completed;
        let refs = referenced_all(&[s]);
        assert!(refs.contains(&vigilrec_capture::normalize(&media)));
        assert!(!refs.contains(&vigilrec_capture::normalize(&other)));
    }

    #[test]
    fn shared_staging_root_does_not_sweep_other_domain_parts() {
        // 复现生产事故：profiles.* 都没配 storage_root，全都共用同一个 staging 根；
        // 字母序第一个域（amateurtv）清扫时如果只参考本域会话，就会把 soop 的
        // 待合并分片当无主目录整个删掉。
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let archive = dir.path().join("archive");
        let nested = staging.join("soop/졍비지/20261216");
        std::fs::create_dir_all(&nested).unwrap();
        let part = nested.join("졍비지_20261216_123153-P01.mp4");
        std::fs::write(&part, vec![0u8; 64]).unwrap();

        let mut set = LifecycleSet::new();
        for domain in ["amateurtv", "soop"] {
            set.add(DomainLifecycle::new(
                domain,
                &staging,
                &archive,
                Watermark::new(15, 5, 0),
                vigilrec_capture::JanitorConfig {
                    grace_sec: 0,
                    min_archive_bytes: 0,
                    retention: vigilrec_config::profile::RetentionPolicy::default(),
                    reserve_bytes: 0,
                    batch: vigilrec_capture::janitor::RETENTION_BATCH,
                },
            ));
        }
        // 真实会话里 profile 可能是 None（房间没显式写 profile），仍必须受保护
        let list = vec![session(1, None, part.to_str().unwrap())];
        let _ = tick_once(&mut set, Some(&list), now_ms());
        assert!(part.exists(), "共享 staging 根下其它域的分片绝不能被误删");
    }

    #[test]
    fn tick_once_without_sessions_only_probes() {
        // 读不到会话表时：水位照判（该停录就停录），但一个文件都不许删。
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("fsw/staging");
        let nested = staging.join("p/h/20261204");
        std::fs::create_dir_all(&nested).unwrap();
        let orphan = nested.join("orphan.flv");
        std::fs::write(&orphan, vec![0u8; 64]).unwrap();

        let mut set = LifecycleSet::new();
        set.add(lifecycle(dir.path(), "fsw", u64::MAX / 2));

        let reports = tick_once(&mut set, None, now_ms());
        assert_eq!(reports.len(), 1);
        assert!(!reports[0].swept, "无会话表时不许扫");
        assert!(reports[0].janitor.is_none());
        assert!(orphan.exists(), "文件必须还在");
    }

    #[test]
    fn tick_once_with_sessions_sweeps_unreferenced() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("fsw/staging/p/h/20261204");
        std::fs::create_dir_all(&nested).unwrap();
        let orphan = nested.join("orphan.flv");
        std::fs::write(&orphan, vec![0u8; 64]).unwrap();

        let mut set = LifecycleSet::new();
        set.add(lifecycle(dir.path(), "fsw", 0));

        // 会话表里没有这个文件 → 无主 → 过了宽限期就该删
        let list = vec![session(1, Some("fsw"), "/elsewhere/other.flv")];
        let reports = tick_once(&mut set, Some(&list), now_ms());
        assert!(reports[0].swept);
        assert!(!orphan.exists(), "无主文件该被清掉");
    }

    #[test]
    fn tick_once_keeps_referenced_file() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("fsw/staging/p/h/20261204");
        std::fs::create_dir_all(&nested).unwrap();
        let live = nested.join("live.flv");
        std::fs::write(&live, vec![0u8; 64]).unwrap();

        let mut set = LifecycleSet::new();
        set.add(lifecycle(dir.path(), "fsw", 0));

        let list = vec![session(1, Some("fsw"), &live.display().to_string())];
        tick_once(&mut set, Some(&list), now_ms());
        assert!(live.exists(), "在录文件不许被清");
    }
}
