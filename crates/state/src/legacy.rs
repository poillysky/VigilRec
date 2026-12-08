//! 旧 Go 实现 `data/records.jsonl` 的只读迁移。
//!
//! 对齐 girlscam `crates/state/src/legacy.rs`：旧格式一条记录对应一次录制（可能
//! 含多段产物），新库用 [`ArtifactRecord`] 表达已落盘成品。**导入只补索引，不移动、
//! 不删除任何磁盘文件**——磁盘真相不变，只是把成品补进库好让前端/清理逻辑看得到。
//!
//! # 与参考实现的字段差异
//!
//! VigilRec 的 [`ArtifactRecord`] 比 girlscam 多几个字段（`container`/`verified`/
//! `suspect`/`post_tasks`/`source_sessions`），导入时按「最保守」填：容器按扩展名
//! 归一（未知则空串）、`verified=false`、`suspect=false`、任务与来源会话留空。
//!
//! # 幂等
//!
//! 按成品**绝对路径**去重：同一份 jsonl 重复导入不会产生重复记录；已是新库
//! 产物的路径也会被跳过。这样迁移可以放心重跑。

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::db::StoreError;
use crate::disk::now_ms;
use crate::models::ArtifactRecord;
use crate::repo::Repo;

/// 旧 `store.Record` 的子集：只取迁移需要的字段，其余忽略。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LegacyRecord {
    /// 旧记录 id（不迁移为新 id，仅备查）。
    #[serde(default)]
    pub id: String,
    /// 平台名（douyin/stripchat/baoyu…）。
    #[serde(default)]
    pub platform: String,
    /// 房间 url（用于派生稳定 room_id）。
    #[serde(default)]
    pub url: String,
    /// 主播名（备查，不落新库）。
    #[serde(default)]
    pub host: String,
    /// 标题（备查，不落新库）。
    #[serde(default)]
    pub title: String,
    /// 单文件产物路径。
    #[serde(default)]
    pub file: String,
    /// 多段产物路径（`file` 为空时取第一个非空）。
    #[serde(default)]
    pub files: Vec<String>,
    /// 开始时间（秒）。
    #[serde(default)]
    pub started_at: i64,
    /// 结束时间（秒）。
    #[serde(default)]
    pub ended_at: i64,
    /// 时长（秒，浮点）。
    #[serde(default)]
    pub duration: f64,
    /// 字节数。
    #[serde(default)]
    pub size: i64,
    /// 状态：只有 `done` 才导入。
    #[serde(default)]
    pub status: String,
    /// 错误信息（备查）。
    #[serde(default)]
    pub error: String,
}

/// 一次导入的统计。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ImportReport {
    /// 合法解析出的记录数。
    pub total: usize,
    /// 新写入的产物索引数。
    pub imported: usize,
    /// 已存在（按产物路径去重）而跳过的记录数。
    pub existing: usize,
    /// 路径为空或状态非 done 的记录数。
    pub skipped: usize,
    /// JSONL 中无法解析的行数。
    pub invalid: usize,
}

impl Repo {
    /// 读取 JSONL 并导入；单行损坏只计入 `invalid`，不中断整体导入。
    pub fn import_legacy_jsonl(&self, path: impl AsRef<Path>) -> Result<ImportReport, StoreError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| StoreError::Io {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
        let mut records = Vec::new();
        let mut invalid = 0usize;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<LegacyRecord>(line) {
                Ok(record) => records.push(record),
                Err(_) => invalid += 1,
            }
        }
        let mut report = self.import_legacy_records(&records)?;
        report.invalid = invalid;
        Ok(report)
    }

    /// 幂等导入：按 `path` 去重，重复执行不会产生重复统计。
    pub fn import_legacy_records(
        &self,
        records: &[LegacyRecord],
    ) -> Result<ImportReport, StoreError> {
        let existing: HashSet<String> = self
            .list_artifacts()?
            .into_iter()
            .map(|artifact| artifact.path)
            .collect();
        let mut seen = existing;
        let mut report = ImportReport {
            total: records.len(),
            ..Default::default()
        };

        for record in records {
            let Some(path) = legacy_path(record) else {
                report.skipped += 1;
                continue;
            };
            if record.status != "done" {
                report.skipped += 1;
                continue;
            }
            if seen.contains(&path) {
                report.existing += 1;
                continue;
            }
            let now = now_ms();
            let duration_ms = if record.duration > 0.0 {
                (record.duration * 1000.0).round() as u64
            } else {
                let secs = record.ended_at.saturating_sub(record.started_at).max(0);
                u64::try_from(secs.saturating_mul(1000)).unwrap_or(0)
            };
            let container = Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .map(crate::layout::normalize_container)
                .unwrap_or_default();
            self.put_artifact(&ArtifactRecord {
                id: crate::ids::artifact_id(i64::try_from(now).unwrap_or(0)),
                // 旧记录没有新会话概念，统一挂到 0 表示历史导入。
                session_id: 0,
                room_id: crate::models::room_id_for(&record.url),
                path: path.clone(),
                size_bytes: u64::try_from(record.size.max(0)).unwrap_or(0),
                duration_ms,
                container,
                verified: false,
                suspect: false,
                created_at: if record.started_at > 0 {
                    record.started_at.saturating_mul(1000)
                } else {
                    i64::try_from(now).unwrap_or(0)
                },
                post_tasks: Vec::new(),
                source_sessions: Vec::new(),
            })?;
            seen.insert(path);
            report.imported += 1;
        }
        Ok(report)
    }
}

/// 从旧记录里取产物路径：优先 `file`，否则 `files` 里第一个非空；统一成绝对路径。
fn legacy_path(record: &LegacyRecord) -> Option<String> {
    let raw = if !record.file.trim().is_empty() {
        record.file.trim()
    } else {
        record
            .files
            .iter()
            .map(|item| item.trim())
            .find(|item| !item.is_empty())?
    };
    let path = std::path::absolute(raw)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| raw.to_string());
    Some(path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn record(path: &str, status: &str) -> LegacyRecord {
        LegacyRecord {
            id: "20260101000000.000000000".to_string(),
            platform: "douyin".to_string(),
            url: "https://live.douyin.com/1".to_string(),
            file: path.to_string(),
            started_at: 1_767_225_600,
            ended_at: 1_767_229_200,
            duration: 3600.0,
            size: 1024,
            status: status.to_string(),
            ..Default::default()
        }
    }

    fn abs(p: &str) -> String {
        std::path::absolute(p)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn imports_done_and_is_idempotent() {
        let repo = Repo::in_memory().unwrap();
        let recs = vec![
            record("/media/a.mp4", "done"),
            record("/media/b.mp4", "done"),
        ];
        let r1 = repo.import_legacy_records(&recs).unwrap();
        assert_eq!(r1.imported, 2);
        assert_eq!(r1.existing, 0);
        // 再导一次：全部按路径去重。
        let r2 = repo.import_legacy_records(&recs).unwrap();
        assert_eq!(r2.imported, 0);
        assert_eq!(r2.existing, 2);
        // 库里有两条成品，路径为绝对路径。
        let arts = repo.list_artifacts().unwrap();
        assert_eq!(arts.len(), 2);
        assert!(arts.iter().any(|a| a.path == abs("/media/a.mp4")));
        assert!(arts.iter().all(|a| a.container == "mp4"));
        assert!(arts.iter().all(|a| !a.verified && !a.suspect));
        assert!(arts.iter().all(|a| a.session_id == 0));
        assert_eq!(arts[0].duration_ms, 3_600_000);
    }

    #[test]
    fn skips_non_done_and_empty_path() {
        let repo = Repo::in_memory().unwrap();
        let recs = vec![
            record("/media/a.mp4", "error"),
            record("", "done"),
            record("/media/c.mp4", "done"),
        ];
        let r = repo.import_legacy_records(&recs).unwrap();
        assert_eq!(r.total, 3);
        assert_eq!(r.imported, 1);
        assert_eq!(r.skipped, 2);
    }

    #[test]
    fn parses_jsonl_and_counts_invalid_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("records.jsonl");
        let body = format!(
            "{}\n{}\nnot-json\n\n",
            serde_json::to_string(&record("/media/x.mp4", "done")).unwrap(),
            serde_json::to_string(&record("/media/y.mp4", "done")).unwrap(),
        );
        std::fs::write(&file, body).unwrap();
        let repo = Repo::in_memory().unwrap();
        let report = repo.import_legacy_jsonl(&file).unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(report.invalid, 1);
        // 空行不计入 invalid。
        assert_eq!(report.total, 2);
    }

    #[test]
    fn files_list_used_when_file_empty() {
        let repo = Repo::in_memory().unwrap();
        let mut rec = record("", "done");
        rec.files = vec!["  ".to_string(), "/media/z.mkv".to_string()];
        let r = repo.import_legacy_records(&[rec]).unwrap();
        assert_eq!(r.imported, 1);
        let art = &repo.list_artifacts().unwrap()[0];
        assert_eq!(art.path, abs("/media/z.mkv"));
        // 未知容器按 normalize_container 归一到 mp4。
        assert_eq!(art.container, "mp4");
    }
}
