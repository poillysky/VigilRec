//! schema 迁移脚本（`docs/1-架构/04-数据模型与API契约.md` §6）。
//!
//! 框架（`Migration` / `Store::migrate`）在 [`crate::db`]，这里只放**真实的数据修复**：
//! 每个 `to` 对应一次版本号推进，`run` 必须能在旧库上重跑而不破坏新数据。

use std::path::Path;

use redb::{ReadableTable, WriteTransaction};
use serde_json::Value;

use crate::db::{Migration, StoreError, T_ARTIFACTS};

/// 迁移注册表（按 `to` 升序，`to` 必须 <= `SCHEMA_VERSION`）。
pub const MIGRATIONS: &[Migration] = &[Migration {
    to: 2,
    run: backfill_artifact_suspect,
}];

/// v1 → v2：给老成品记录补 `suspect` 镜像字段。
///
/// `ArtifactRecord.suspect` 是文件侧 `{media}.suspect` 的 DB 镜像（唯一真相在
/// 侧车文件），但它**没有 `serde(default)`**：v1 时期写入的 JSON 缺这个键，
/// 升级后 `Repo::get_artifact` / `list_artifacts` 会直接反序列化失败，整个成品
/// 列表和下载页都打不开。这里按侧车标记的实际状态回填，缺失标记回填 `false`。
///
/// 只动缺键的行；已有 `suspect` 的行一律不改写，保证重跑幂等。
fn backfill_artifact_suspect(txn: &WriteTransaction) -> Result<(), StoreError> {
    let mut patched: Vec<(String, String)> = Vec::new();
    {
        let table = txn.open_table(T_ARTIFACTS)?;
        for row in table.iter()? {
            let (key, value) = row?;
            let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(value.value()) else {
                // 坏 JSON 留给上层按「读取失败」处理，迁移不猜它的语义。
                continue;
            };
            if obj.contains_key("suspect") {
                continue;
            }
            let suspect = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .is_some_and(|p| crate::suspect::is_marked(Path::new(p)));
            obj.insert("suspect".to_owned(), Value::Bool(suspect));
            patched.push((key.value().to_owned(), Value::Object(obj).to_string()));
        }
    }
    {
        // redb 不允许在持有 iter 的同时改表，先收集再写回。
        let mut table = txn.open_table(T_ARTIFACTS)?;
        for (id, json) in patched {
            table.insert(id.as_str(), json.as_str())?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::db::{Store, KV_SCHEMA_VERSION, SCHEMA_VERSION};
    use crate::repo::Repo;
    use crate::suspect::mark;

    /// 造一个 v1 库：版本显式写 1，成品 JSON 故意缺 `suspect`。
    fn seed_v1(db_path: &Path, media: &Path) {
        let store = Store::open(db_path).unwrap();
        store.set_kv(KV_SCHEMA_VERSION, "1").unwrap();
        let json = serde_json::json!({
            "id": "a1",
            "session_id": 1,
            "room_id": "r1",
            "path": media.to_string_lossy(),
            "size_bytes": 42,
            "duration_ms": 1000,
            "container": "mp4",
            "verified": true,
            "created_at": 1,
            "post_tasks": [],
            "source_sessions": [1],
        })
        .to_string();
        let txn = store.db().begin_write().unwrap();
        {
            let mut table = txn.open_table(T_ARTIFACTS).unwrap();
            table.insert("a1", json.as_str()).unwrap();
        }
        txn.commit().unwrap();
    }

    fn raw_artifact(store: &Store) -> String {
        let txn = store.db().begin_read().unwrap();
        let table = txn.open_table(T_ARTIFACTS).unwrap();
        table
            .get("a1")
            .unwrap()
            .expect("成品记录必须存在")
            .value()
            .to_owned()
    }

    #[test]
    fn migration_advances_version_and_backfills_suspect() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.redb");
        let media = dir.path().join("old.mp4");
        // 侧车标记是唯一真相：老库缺 DB 镜像时按它回填 true。
        mark(&media, &["legacy quality".to_owned()]).unwrap();
        seed_v1(&db_path, &media);

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), Some(2));
        assert_eq!(store.schema_version().unwrap(), Some(SCHEMA_VERSION));

        let artifact = Repo::new(store)
            .get_artifact("a1")
            .unwrap()
            .expect("迁移后成品必须能反序列化");
        assert!(artifact.suspect, "侧车有标记时 DB 镜像应回填 true");
        assert_eq!(artifact.path, media.to_string_lossy());
        assert_eq!(artifact.size_bytes, 42);
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.redb");
        let media = dir.path().join("clean.mp4");
        seed_v1(&db_path, &media);

        let first = Store::open(&db_path).unwrap();
        assert_eq!(first.schema_version().unwrap(), Some(SCHEMA_VERSION));
        let after_first = raw_artifact(&first);
        drop(first);

        // 重复打开 + 显式再跑一次：版本号与行内容都不能被二次改写。
        for _ in 0..2 {
            let store = Store::open(&db_path).unwrap();
            store.migrate().unwrap();
            assert_eq!(store.schema_version().unwrap(), Some(SCHEMA_VERSION));
            assert_eq!(raw_artifact(&store), after_first);
        }
        let artifact = Repo::new(Store::open(&db_path).unwrap())
            .get_artifact("a1")
            .unwrap()
            .unwrap();
        assert!(!artifact.suspect, "无侧车标记时回填 false");
    }
}
