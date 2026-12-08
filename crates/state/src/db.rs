//! 状态库（`docs/2-分层设计/13-L4存储层与恢复.md` §7.2）。
//!
//! # 为什么是 redb 而不是 SQLite / JSON 文件
//!
//! - **纯 Rust 单二进制**：SQLite 要 `libsqlite3-sys`（C 依赖 + `cc` 构建），
//!   与「禁止 cgo / 单一静态二进制」的硬约束冲突。
//! - **崩溃安全是内建的**：redb 用 copy-on-write B-tree + 双 meta 页，写入
//!   要么整体生效要么完全不生效，不需要我们自己实现 WAL。红线 9「崩溃后不留
//!   半截元数据」直接由事务保证。
//! - **值可以存 JSON**：表定义是 `&str → &str`，加字段不用改 schema。这对
//!   本项目很关键——`SessionRecord`/`ArtifactRecord` 还会长字段，每加一个就写
//!   一次迁移脚本是纯负担。
//!
//! # 表清单
//!
//! | 表 | 键 | 值 | 用途 |
//! |---|---|---|---|
//! | `rooms` | room_id | `RoomRecord` | 房间快照 |
//! | `sessions` | session_id | `SessionRecord` | 会话 |
//! | `segments` | (session_id, seq) | `SegmentRecord` | 分片 |
//! | `artifacts` | artifact_id | `ArtifactRecord` | 成品 |
//! | `tasks` | task_id | `TaskRecord` | 后处理任务 |
//! | `events` | seq | `EventRecord` | 事件流水 |
//! | `kv` | key | value | schema 版本、自增序列 |
//!
//! `sessions` 只按 id 建主键，不建 `status` 二级索引：会话量级是「每房间每天几条」，
//! 全表扫描（几百条）比维护二级索引的一致性代价低得多——索引漏更新会让
//! 「找出所有 recording 的会话」静默漏记录，而这类漏检正是恢复流程最怕的。
//!
//! # schema_version
//!
//! `kv["schema_version"]` 是唯一权威。比当前版本**低** → 依次跑迁移；
//! 比当前版本**高** → 拒绝打开（用新版本写的库可能含本版本不认识的语义，
//! 强行降级读会丢字段，甚至把新字段当旧字段解释）。

use std::path::Path;

use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition, WriteTransaction};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// 当前 schema 版本（`docs/1-架构/04-数据模型与API契约.md` §6）。
///
/// 加字段不用升版本（值是 JSON，缺字段靠 `serde(default)` 或 `Option` 兜底）；
/// 只有**改语义**（同一字段含义变了）或**删表**才升。
pub const SCHEMA_VERSION: u32 = 2;

/// `kv["schema_version"]` 的键名。
pub const KV_SCHEMA_VERSION: &str = "schema_version";
/// `kv["next_session_id"]` 的键名。
pub const KV_NEXT_SESSION_ID: &str = "next_session_id";
/// `kv["next_event_seq"]` 的键名。
pub const KV_NEXT_EVENT_SEQ: &str = "next_event_seq";
/// `kv["next_artifact_seq"]` 的键名（成品 id 用时间戳 + 短序号）。
pub const KV_NEXT_ARTIFACT_SEQ: &str = "next_artifact_seq";
/// `kv["next_task_seq"]` 的键名。
pub const KV_NEXT_TASK_SEQ: &str = "next_task_seq";

/// 房间表。
pub const T_ROOMS: TableDefinition<&str, &str> = TableDefinition::new("rooms");
/// 会话表。
pub const T_SESSIONS: TableDefinition<u64, &str> = TableDefinition::new("sessions");
/// 分片表。
pub const T_SEGMENTS: TableDefinition<(u64, u64), &str> = TableDefinition::new("segments");
/// 成品表。
pub const T_ARTIFACTS: TableDefinition<&str, &str> = TableDefinition::new("artifacts");
/// 后处理任务表。
pub const T_TASKS: TableDefinition<&str, &str> = TableDefinition::new("tasks");
/// 事件表。
pub const T_EVENTS: TableDefinition<u64, &str> = TableDefinition::new("events");
/// 键值表（schema 版本、自增序列）。
pub const T_KV: TableDefinition<&str, &str> = TableDefinition::new("kv");

/// 全部表定义（建表/统计/测试共用，避免新增表时漏一处）。
pub const ALL_TABLES: [&str; 7] = [
    "rooms",
    "sessions",
    "segments",
    "artifacts",
    "tasks",
    "events",
    "kv",
];

/// 状态库错误。
///
/// 刻意不把 `redb::DatabaseError` 等类型暴露到公开签名：redb 的这些错误类型
/// 很大（`result_large_err`），且一旦上层 `match` 了具体变体，换后端就是破坏
/// 性改动。统一转成带上下文的字符串，日志里够用。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// 打开/创建数据库失败。
    #[error("打开状态库失败（{path}）：{detail}")]
    Open {
        /// 库文件路径。
        path: String,
        /// 底层错误。
        detail: String,
    },
    /// 事务提交失败。
    #[error("提交事务失败：{0}")]
    Commit(String),
    /// 表操作失败。
    #[error("表操作失败：{0}")]
    Table(String),
    /// JSON 编解码失败。
    #[error("序列化失败：{0}")]
    Json(String),
    /// schema 版本不兼容。
    #[error("状态库 schema 版本 {found} 与程序要求的 {expected} 不兼容")]
    SchemaVersion {
        /// 库里记录的版本。
        found: u32,
        /// 程序要求的版本。
        expected: u32,
    },
    /// 迁移失败。
    #[error("schema 迁移到 v{to} 失败：{detail}")]
    Migrate {
        /// 目标版本。
        to: u32,
        /// 底层错误。
        detail: String,
    },
    /// 记录不存在。
    #[error("记录不存在：{0}")]
    NotFound(String),
    /// 文件读写失败（旧库导入等场景）。
    #[error("文件操作失败（{path}）：{detail}")]
    Io {
        /// 文件路径。
        path: String,
        /// 底层错误。
        detail: String,
    },
}

impl From<redb::DatabaseError> for StoreError {
    fn from(e: redb::DatabaseError) -> Self {
        Self::Open {
            path: String::new(),
            detail: e.to_string(),
        }
    }
}

impl From<redb::TransactionError> for StoreError {
    fn from(e: redb::TransactionError) -> Self {
        Self::Commit(e.to_string())
    }
}

impl From<redb::TableError> for StoreError {
    fn from(e: redb::TableError) -> Self {
        Self::Table(e.to_string())
    }
}

impl From<redb::StorageError> for StoreError {
    fn from(e: redb::StorageError) -> Self {
        Self::Table(e.to_string())
    }
}

impl From<redb::CommitError> for StoreError {
    fn from(e: redb::CommitError) -> Self {
        Self::Commit(e.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e.to_string())
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io {
            path: String::new(),
            detail: e.to_string(),
        }
    }
}

/// 状态库句柄。
///
/// `Database` 内部已用 `Arc`，克隆 `Store` 是廉价的（多线程共享同一库）。
#[derive(Clone)]
pub struct Store {
    db: std::sync::Arc<Database>,
    path: std::sync::Arc<str>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

impl Store {
    /// 打开（或创建）库文件，跑迁移，建齐所有表。
    ///
    /// 父目录会自动创建——`data/` 在首次启动时不存在是常态。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| StoreError::Open {
                    path: path.display().to_string(),
                    detail: format!("创建父目录失败：{e}"),
                })?;
            }
        }
        let db = Database::create(path).map_err(|e| StoreError::Open {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
        let store = Self {
            db: std::sync::Arc::new(db),
            path: std::sync::Arc::from(path.display().to_string()),
        };
        store.migrate()?;
        Ok(store)
    }

    /// 内存库（测试用；进程退出即丢）。
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let db = redb::Builder::new()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|e| StoreError::Open {
                path: ":memory:".into(),
                detail: e.to_string(),
            })?;
        let store = Self {
            db: std::sync::Arc::new(db),
            path: std::sync::Arc::from(":memory:"),
        };
        store.migrate()?;
        Ok(store)
    }

    /// 库文件路径（`:memory:` 表示内存库）。
    pub fn path(&self) -> &str {
        &self.path
    }

    /// 底层 `Database`（仓储实现用）。
    pub(crate) fn db(&self) -> &Database {
        &self.db
    }

    /// 建表 + 版本检查 + 迁移。
    pub fn migrate(&self) -> Result<(), StoreError> {
        // 先建齐所有表：读事务打开不存在的表会报错，而首次启动时库是空的。
        let txn = self.db.begin_write()?;
        {
            txn.open_table(T_ROOMS)?;
            txn.open_table(T_SESSIONS)?;
            txn.open_table(T_SEGMENTS)?;
            txn.open_table(T_ARTIFACTS)?;
            txn.open_table(T_TASKS)?;
            txn.open_table(T_EVENTS)?;
            txn.open_table(T_KV)?;
        }
        txn.commit()?;

        let found = self.schema_version()?;
        match found {
            None => {
                // 全新库：写入当前版本
                self.set_kv(KV_SCHEMA_VERSION, &SCHEMA_VERSION.to_string())?;
                Ok(())
            }
            Some(v) if v == SCHEMA_VERSION => Ok(()),
            Some(v) if v < SCHEMA_VERSION => {
                for step in MIGRATIONS.iter().filter(|m| m.to > v) {
                    let txn = self.db.begin_write()?;
                    (step.run)(&txn).map_err(|e| StoreError::Migrate {
                        to: step.to,
                        detail: e.to_string(),
                    })?;
                    {
                        let mut kv = txn.open_table(T_KV)?;
                        let to = step.to.to_string();
                        kv.insert(KV_SCHEMA_VERSION, to.as_str())?;
                    }
                    txn.commit()?;
                }
                Ok(())
            }
            Some(v) => Err(StoreError::SchemaVersion {
                found: v,
                expected: SCHEMA_VERSION,
            }),
        }
    }

    /// 读 schema 版本；库为空返回 `None`。
    pub fn schema_version(&self) -> Result<Option<u32>, StoreError> {
        let Some(raw) = self.get_kv(KV_SCHEMA_VERSION)? else {
            return Ok(None);
        };
        // 版本号坏掉不该让启动失败：当作「不认识」交给 migrate 处理
        Ok(raw.parse::<u32>().ok())
    }

    /// 读一个 kv 值。
    pub fn get_kv(&self, key: &str) -> Result<Option<String>, StoreError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(T_KV)?;
        Ok(table.get(key)?.map(|v| v.value().to_string()))
    }

    /// 写一个 kv 值。
    pub fn set_kv(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(T_KV)?;
            table.insert(key, value)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 取下一个自增序列（原子：读-加-写在同一个写事务里）。
    ///
    /// 起始值 1（0 留给「未分配」语义）。
    pub fn next_seq(&self, key: &str) -> Result<u64, StoreError> {
        let txn = self.db.begin_write()?;
        let next = {
            let mut table = txn.open_table(T_KV)?;
            let cur = table
                .get(key)?
                .and_then(|v| v.value().parse::<u64>().ok())
                .unwrap_or(0);
            let next = cur.saturating_add(1);
            let s = next.to_string();
            table.insert(key, s.as_str())?;
            next
        };
        txn.commit()?;
        Ok(next)
    }

    /// 各表行数（诊断/测试用）。
    pub fn table_counts(&self) -> Result<Vec<(&'static str, u64)>, StoreError> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::with_capacity(ALL_TABLES.len());
        for name in ALL_TABLES {
            let n = match name {
                "rooms" => txn.open_table(T_ROOMS)?.len()?,
                "sessions" => txn.open_table(T_SESSIONS)?.len()?,
                "segments" => txn.open_table(T_SEGMENTS)?.len()?,
                "artifacts" => txn.open_table(T_ARTIFACTS)?.len()?,
                "tasks" => txn.open_table(T_TASKS)?.len()?,
                "events" => txn.open_table(T_EVENTS)?.len()?,
                "kv" => txn.open_table(T_KV)?.len()?,
                // ALL_TABLES 与上面的分支必须同步；漏一个说明改了常量忘了改这里
                other => {
                    return Err(StoreError::Table(format!(
                        "ALL_TABLES 里的 `{other}` 没有对应的计数分支"
                    )))
                }
            };
            out.push((name, n));
        }
        Ok(out)
    }
}

/// 一次 schema 迁移。
pub struct Migration {
    /// 迁移完成后的版本号。
    pub to: u32,
    /// 迁移逻辑。
    pub run: fn(&WriteTransaction) -> Result<(), StoreError>,
}

/// 迁移注册表（按 `to` 升序）。
///
/// 具体脚本在 [`crate::migrations`]：加迁移时把 `SCHEMA_VERSION` 加一并在注册表
/// 末尾追加一项，`migrate()` 会自动跑所有 `to > 当前库版本` 的步骤。
pub use crate::migrations::MIGRATIONS;

/// 把值序列化成 JSON 文本。
pub(crate) fn to_json<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(StoreError::from)
}

/// 从 JSON 文本反序列化。
pub(crate) fn from_json<T: DeserializeOwned>(raw: &str, what: &str) -> Result<T, StoreError> {
    serde_json::from_str(raw).map_err(|e| StoreError::Json(format!("{what} 解析失败：{e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fresh_db_records_current_version() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.schema_version().unwrap(), Some(SCHEMA_VERSION));
        assert_eq!(s.path(), ":memory:");
    }

    #[test]
    fn all_tables_exist_after_open() {
        let s = Store::open_in_memory().unwrap();
        let counts = s.table_counts().unwrap();
        assert_eq!(counts.len(), ALL_TABLES.len());
        for (name, n) in counts {
            // kv 表在 open 时就会写入 schema_version，其余表必须为空
            let expected = u64::from(name == "kv");
            assert_eq!(n, expected, "新库的 {name} 表行数不对");
        }
    }

    #[test]
    fn kv_roundtrip() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.get_kv("nope").unwrap().is_none());
        s.set_kv("k", "v").unwrap();
        assert_eq!(s.get_kv("k").unwrap().as_deref(), Some("v"));
        s.set_kv("k", "v2").unwrap();
        assert_eq!(s.get_kv("k").unwrap().as_deref(), Some("v2"));
    }

    #[test]
    fn next_seq_is_monotonic_and_persistent() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.next_seq("c").unwrap(), 1);
        assert_eq!(s.next_seq("c").unwrap(), 2);
        assert_eq!(s.next_seq("c").unwrap(), 3);
        // 另一个 key 独立计数
        assert_eq!(s.next_seq("d").unwrap(), 1);
        assert_eq!(s.get_kv("c").unwrap().as_deref(), Some("3"));
    }

    #[test]
    fn file_db_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let s = Store::open(&path).unwrap();
            s.set_kv("hello", "world").unwrap();
            assert_eq!(s.next_seq(KV_NEXT_SESSION_ID).unwrap(), 1);
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.get_kv("hello").unwrap().as_deref(), Some("world"));
        assert_eq!(
            s.next_seq(KV_NEXT_SESSION_ID).unwrap(),
            2,
            "序列要跨重启继续"
        );
        assert_eq!(s.schema_version().unwrap(), Some(SCHEMA_VERSION));
    }

    #[test]
    fn open_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/state.redb");
        let s = Store::open(&path).unwrap();
        assert!(path.exists());
        assert!(s.path().ends_with("state.redb"));
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let s = Store::open(&path).unwrap();
            // 伪装成未来版本写的库
            s.set_kv(KV_SCHEMA_VERSION, &(SCHEMA_VERSION + 1).to_string())
                .unwrap();
        }
        let err = Store::open(&path).unwrap_err();
        match err {
            StoreError::SchemaVersion { found, expected } => {
                assert_eq!(found, SCHEMA_VERSION + 1);
                assert_eq!(expected, SCHEMA_VERSION);
            }
            other => panic!("期望 SchemaVersion，实得 {other:?}"),
        }
    }

    #[test]
    fn corrupt_version_string_is_treated_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let s = Store::open(&path).unwrap();
            s.set_kv(KV_SCHEMA_VERSION, "not-a-number").unwrap();
        }
        // 解析失败 → schema_version() 返 None → migrate 走「全新库」分支重写版本
        let s = Store::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), Some(SCHEMA_VERSION));
    }

    #[test]
    fn migrations_table_is_ordered() {
        let mut last = 0;
        for m in MIGRATIONS {
            assert!(m.to > last, "迁移必须按目标版本升序且不重复");
            last = m.to;
        }
        assert!(
            last <= SCHEMA_VERSION,
            "迁移目标版本不能超过 SCHEMA_VERSION"
        );
    }

    #[test]
    fn json_helpers_report_context() {
        let err = from_json::<u32>("{", "会话记录").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("会话记录"), "错误信息要带上下文：{msg}");
    }
}
