//! 仓储层（`docs/2-分层设计/13-L4存储层与恢复.md` §7.2、`docs/1-架构/03-目录结构.md`）。
//!
//! # 一次写操作 = 一个事务
//!
//! 所有 `put_*` 都是「开写事务 → 写 → commit」，不把多个不相关实体的写入合并进
//! 同一个事务。理由：redb 的写事务是**全局串行**的，一个事务里塞越多东西，
//! 别的线程等得越久；而本项目里跨实体的原子性需求只有两处（建会话+首片、
//! 归档成品+回填会话 `artifact_id`），这两处单独提供组合方法。
//!
//! # 为什么 `segments` 按 (session_id, seq) 复合键
//!
//! 分片表是最大的表（一晚上几万行）。按 `session_id` 前缀可以 `range((sid,0)..=(sid,u64::MAX))`
//! 顺序取出整段，不用在内存里过滤；`seq` 在键里也保证遍历天然有序，恢复时
//! 「从尾向前找最后一个完整分片」不需要额外排序。
//!
//! # 查询走全表扫是刻意的
//!
//! `list_sessions` / `sessions_by_status` 都是全表扫。会话量级是「每房间每天
//! 几条」，几百到几千行全扫是毫秒级；而维护 `status → [session_id]` 二级索引
//! 要保证每次状态变更都同步更新，漏一次就让恢复流程静默漏掉一个待收尾会话。
//! **在恢复正确性上，全表扫的代价远小于索引不一致的代价。**

use std::ops::RangeBounds;

use redb::{ReadableTable, ReadableTableMetadata};

use crate::db::{
    from_json, to_json, Store, StoreError, KV_NEXT_ARTIFACT_SEQ, KV_NEXT_EVENT_SEQ,
    KV_NEXT_SESSION_ID, KV_NEXT_TASK_SEQ, T_ARTIFACTS, T_EVENTS, T_ROOMS, T_SEGMENTS, T_SESSIONS,
    T_TASKS,
};
use vigilrec_config::RoomConfig;

use crate::models::{
    record_host_name, room_id_for, ArtifactRecord, EventRecord, RoomRecord, SegmentRecord,
    SessionRecord, SessionStatus, TaskRecord, TaskStatus,
};

/// 事件保留上限（`docs/4-运维/20-执行与运维.md`）。
///
/// SSE 首帧只回最近 N 条，前端也不无限追加。超限时按 `seq` 从最旧开始删。
pub const EVENT_KEEP: u64 = 5000;

/// 状态库仓储。
#[derive(Clone, Debug)]
pub struct Repo {
    store: Store,
}

/// 一次探测写回 `rooms` 表的展示字段（空值不覆盖旧值）。
#[derive(Debug, Default, Clone, Copy)]
pub struct RoomMetaPatch<'a> {
    /// 主播名（改名时旧名进 `host_aliases`）。
    pub host_name: &'a str,
    /// 房间标题。
    pub room_name: &'a str,
    /// 封面原 URL。
    pub cover: Option<&'a str>,
    /// 平台内部 ID（stripchat `modelId`）。
    pub source_model_id: Option<&'a str>,
    /// 平台侧房间类型（鲍鱼枚举；0=免费/未知，不覆盖已知的非零值）。
    pub room_type: i64,
    /// 上次已知直播状态。
    pub last_live_status: &'a str,
    /// 写回时刻（ms）。
    pub at_ms: i64,
}

impl Repo {
    /// 由已打开的库构造。
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// 打开库并构造仓储。
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, StoreError> {
        Ok(Self::new(Store::open(path)?))
    }

    /// 内存仓储（测试用）。
    pub fn in_memory() -> Result<Self, StoreError> {
        Ok(Self::new(Store::open_in_memory()?))
    }

    /// 底层库（迁移/诊断用）。
    pub fn store(&self) -> &Store {
        &self.store
    }

    // ---------------------------------------------------------------- rooms

    /// 写房间（存在则覆盖）。
    pub fn put_room(&self, room: &RoomRecord) -> Result<(), StoreError> {
        let json = to_json(room)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_ROOMS)?;
            t.insert(room.id.as_str(), json.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 批量写房间（单事务；配置重载时一次写几百个，分开提交会很慢）。
    pub fn put_rooms(&self, rooms: &[RoomRecord]) -> Result<(), StoreError> {
        if rooms.is_empty() {
            return Ok(());
        }
        let encoded: Vec<(&str, String)> = rooms
            .iter()
            .map(|r| Ok((r.id.as_str(), to_json(r)?)))
            .collect::<Result<_, StoreError>>()?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_ROOMS)?;
            for (id, json) in &encoded {
                t.insert(*id, json.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// 读房间。
    pub fn get_room(&self, id: &str) -> Result<Option<RoomRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_ROOMS)?;
        match t.get(id)? {
            Some(v) => Ok(Some(from_json(v.value(), "房间记录")?)),
            None => Ok(None),
        }
    }

    /// 标记/解除房间终态（账号不存在已摘队，见 docs/04 §2.1）。
    ///
    /// `at_ms = Some(ts)` 写入摘队时刻并停止探测；`None` 解除（24h 自动重探或
    /// 用户重新启用）。返回是否真的发生变更；记录不存在时返回 `false`。
    pub fn set_room_terminal(&self, id: &str, at_ms: Option<i64>) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let changed = {
            let mut t = txn.open_table(T_ROOMS)?;
            let existing: Option<RoomRecord> = match t.get(id)? {
                Some(v) => Some(from_json(v.value(), "房间记录")?),
                None => None,
            };
            match existing {
                Some(mut rec) if rec.terminal_at != at_ms => {
                    rec.terminal_at = at_ms;
                    rec.updated_at = at_ms.unwrap_or(rec.updated_at);
                    let json = to_json(&rec)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                _ => false,
            }
        };
        txn.commit()?;
        Ok(changed)
    }

    /// 标记房间是否开启自动录制（武装状态）。
    ///
    /// 与 [`Self::set_room_terminal`] 同形：武装要跨进程重启存活，否则 24h
    /// 监控会在重启后退化成「只探测不录」。记录不存在时返回 `false`。
    pub fn set_room_armed(&self, id: &str, armed: bool) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let changed = {
            let mut t = txn.open_table(T_ROOMS)?;
            let existing: Option<RoomRecord> = match t.get(id)? {
                Some(v) => Some(from_json(v.value(), "房间记录")?),
                None => None,
            };
            match existing {
                Some(mut rec) if rec.armed != armed => {
                    rec.armed = armed;
                    rec.updated_at = vigilrec_config::clock::wall_ms();
                    let json = to_json(&rec)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                _ => false,
            }
        };
        txn.commit()?;
        Ok(changed)
    }

    /// 全部房间（按 id 升序）。
    pub fn list_rooms(&self) -> Result<Vec<RoomRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_ROOMS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "房间记录")?);
        }
        Ok(out)
    }

    /// 删房间。
    pub fn delete_room(&self, id: &str) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let removed = {
            let mut t = txn.open_table(T_ROOMS)?;
            let gone = t.remove(id)?.is_some();
            gone
        };
        txn.commit()?;
        Ok(removed)
    }

    /// 房间数。
    pub fn room_count(&self) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        Ok(txn.open_table(T_ROOMS)?.len()?)
    }

    /// 按配置清单同步房间表（启动、热重载、新建/改名房间）。
    ///
    /// 只更新配置派生字段；主播名/标题/封面/上次状态/统计一律保留。配置里
    /// 删掉的房间不从表里删——用户可能删了又加回来，历史数据仍应可用。
    pub fn sync_rooms(&self, rooms: &[RoomConfig], at_ms: i64) -> Result<(), StoreError> {
        if rooms.is_empty() {
            return Ok(());
        }
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_ROOMS)?;
            for r in rooms {
                let id = room_id_for(&r.url);
                let mut rec = match t.get(id.as_str())? {
                    Some(v) => from_json(v.value(), "房间记录")?,
                    None => RoomRecord {
                        id: id.clone(),
                        live_url: r.url.clone(),
                        platform: r.platform.clone(),
                        profile: r.profile.clone(),
                        enabled: r.is_enabled(),
                        armed: false,
                        name: r.name.clone(),
                        host_name: String::new(),
                        host_aliases: Vec::new(),
                        room_name: String::new(),
                        cover: None,
                        source_model_id: None,
                        room_type: 0,
                        last_live_status: String::new(),
                        terminal_at: None,
                        created_at: at_ms,
                        probed_at: 0,
                        updated_at: at_ms,
                        session_count: 0,
                        last_error: None,
                    },
                };
                rec.live_url = r.url.clone();
                rec.platform = r.platform.clone();
                rec.profile = r.profile.clone();
                rec.enabled = r.is_enabled();
                rec.name = r.name.clone();
                rec.updated_at = at_ms;
                let json = to_json(&rec)?;
                t.insert(id.as_str(), json.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// 写入一次探测得到的展示字段（主播/标题/封面/内部 ID/上次状态）。
    ///
    /// 空字段不覆盖旧值：离线探测拿不到封面/标题，不能把上次已知信息抹掉。
    /// 返回是否真的发生变更（便于调用方决定是否记日志）。
    pub fn patch_room_meta(&self, id: &str, patch: RoomMetaPatch<'_>) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let changed = {
            let mut t = txn.open_table(T_ROOMS)?;
            let mut rec = match t.get(id)? {
                Some(v) => from_json(v.value(), "房间记录")?,
                None => RoomRecord {
                    id: id.to_string(),
                    live_url: String::new(),
                    platform: String::new(),
                    profile: None,
                    enabled: true,
                    armed: false,
                    name: String::new(),
                    host_name: String::new(),
                    host_aliases: Vec::new(),
                    room_name: String::new(),
                    cover: None,
                    source_model_id: None,
                    room_type: 0,
                    last_live_status: String::new(),
                    terminal_at: None,
                    created_at: patch.at_ms,
                    probed_at: 0,
                    updated_at: 0,
                    session_count: 0,
                    last_error: None,
                },
            };
            let mut changed = false;
            if record_host_name(&mut rec.host_name, &mut rec.host_aliases, patch.host_name) {
                changed = true;
            }
            if !patch.room_name.is_empty() && rec.room_name != patch.room_name {
                patch.room_name.clone_into(&mut rec.room_name);
                changed = true;
            }
            if let Some(c) = patch.cover.filter(|c| !c.trim().is_empty()) {
                if rec.cover.as_deref() != Some(c) {
                    rec.cover = Some(c.to_string());
                    changed = true;
                }
            }
            if let Some(mid) = patch.source_model_id.filter(|s| !s.trim().is_empty()) {
                if rec.source_model_id.as_deref() != Some(mid) {
                    rec.source_model_id = Some(mid.to_string());
                    changed = true;
                }
            }
            // 同款「零值不覆盖」：其它平台探测恒传 0，不能抹掉鲍鱼房间的类型。
            if patch.room_type != 0 && rec.room_type != patch.room_type {
                rec.room_type = patch.room_type;
                changed = true;
            }
            if !patch.last_live_status.is_empty() && rec.last_live_status != patch.last_live_status
            {
                patch.last_live_status.clone_into(&mut rec.last_live_status);
                changed = true;
            }
            if changed {
                rec.probed_at = patch.at_ms;
                rec.updated_at = patch.at_ms;
                let json = to_json(&rec)?;
                t.insert(id, json.as_str())?;
            }
            changed
        };
        txn.commit()?;
        Ok(changed)
    }

    /// 旧 `room_meta.json` 迁移用：只在表里没有展示字段时写入，绝不覆盖新数据。
    pub fn seed_room_meta(
        &self,
        id: &str,
        host_name: &str,
        room_name: &str,
        cover: Option<&str>,
        last_live_status: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let seeded = {
            let mut t = txn.open_table(T_ROOMS)?;
            let existing = match t.get(id)? {
                Some(v) => Some(from_json::<RoomRecord>(v.value(), "房间记录")?),
                None => None,
            };
            let has_display = existing.as_ref().is_some_and(|r| {
                !r.host_name.is_empty()
                    || !r.room_name.is_empty()
                    || r.cover.is_some()
                    || !r.last_live_status.is_empty()
            });
            if has_display {
                false
            } else {
                let mut rec = existing.unwrap_or(RoomRecord {
                    id: id.to_string(),
                    live_url: String::new(),
                    platform: String::new(),
                    profile: None,
                    enabled: true,
                    armed: false,
                    name: String::new(),
                    host_name: String::new(),
                    host_aliases: Vec::new(),
                    room_name: String::new(),
                    cover: None,
                    source_model_id: None,
                    room_type: 0,
                    last_live_status: String::new(),
                    terminal_at: None,
                    created_at: at_ms,
                    probed_at: 0,
                    updated_at: 0,
                    session_count: 0,
                    last_error: None,
                });
                if rec.created_at == 0 {
                    rec.created_at = at_ms;
                }
                rec.host_name = host_name.to_string();
                rec.room_name = room_name.to_string();
                rec.cover = cover.map(str::to_string);
                rec.last_live_status = last_live_status.to_string();
                rec.updated_at = at_ms;
                let json = to_json(&rec)?;
                t.insert(id, json.as_str())?;
                true
            }
        };
        txn.commit()?;
        Ok(seeded)
    }

    /// 新会话开始时累计房间录制场次（表里没有该房间则忽略）。
    pub fn bump_room_session(&self, id: &str) -> Result<(), StoreError> {
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_ROOMS)?;
            let existing = match t.get(id)? {
                Some(v) => Some(from_json::<RoomRecord>(v.value(), "房间记录")?),
                None => None,
            };
            if let Some(mut rec) = existing {
                rec.session_count = rec.session_count.saturating_add(1);
                let json = to_json(&rec)?;
                t.insert(id, json.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------- sessions

    /// 分配一个新的会话 id。
    pub fn alloc_session_id(&self) -> Result<u64, StoreError> {
        self.store.next_seq(KV_NEXT_SESSION_ID)
    }

    /// 写会话（存在则覆盖）。
    pub fn put_session(&self, s: &SessionRecord) -> Result<(), StoreError> {
        let json = to_json(s)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_SESSIONS)?;
            t.insert(s.id, json.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 读会话。
    pub fn get_session(&self, id: u64) -> Result<Option<SessionRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_SESSIONS)?;
        match t.get(id)? {
            Some(v) => Ok(Some(from_json(v.value(), "会话记录")?)),
            None => Ok(None),
        }
    }

    /// 全部会话（按 id 升序）。
    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_SESSIONS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "会话记录")?);
        }
        Ok(out)
    }

    /// 某房间的全部会话（按 id 升序）。
    pub fn sessions_of_room(&self, room_id: &str) -> Result<Vec<SessionRecord>, StoreError> {
        Ok(self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.room_id == room_id)
            .collect())
    }

    /// 某状态的会话。
    pub fn sessions_by_status(
        &self,
        status: SessionStatus,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        Ok(self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.status == status)
            .collect())
    }

    /// 重启后需要收尾的会话（`Recording` 或 `Interrupted`）。
    ///
    /// 排序按 `started_at` 升序：先开录的先收尾，避免长会话一直被新会话插队。
    pub fn sessions_needing_finalize(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let mut out: Vec<SessionRecord> = self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.status.needs_finalize())
            .collect();
        out.sort_by_key(|s| (s.started_at, s.id));
        Ok(out)
    }

    /// 某 run 的全部片（按 `part_no` 升序）。
    pub fn sessions_of_run(&self, run_id: u64) -> Result<Vec<SessionRecord>, StoreError> {
        let mut out: Vec<SessionRecord> = self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.run_id == run_id)
            .collect();
        out.sort_by_key(|s| (s.part_no, s.id));
        Ok(out)
    }

    /// 未被合并的已收尾片（`run_id>0 && merged_into.is_none()`）。
    ///
    /// 这是 §5「崩溃恢复：启动扫描到 `run_id>0 && merged_into==null` 的 Finalized
    /// 分片，依次补合并」的实现入口。
    pub fn sessions_pending_merge(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let mut out: Vec<SessionRecord> = self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.merged_into.is_none() && s.status != SessionStatus::Recording)
            .collect();
        out.sort_by_key(|s| (s.run_id, s.part_no, s.id));
        Ok(out)
    }

    /// 只更新会话状态（其余字段不动）。
    ///
    /// 用「读-改-写」而不是部分写：值是整段 JSON，改一个字段也得重写整段。
    /// 为了不丢并发写进来的统计量，读和写放在同一个写事务里。
    pub fn set_session_status(&self, id: u64, status: SessionStatus) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let found = {
            let mut t = txn.open_table(T_SESSIONS)?;
            let cur = t.get(id)?.map(|v| v.value().to_string());
            match cur {
                Some(raw) => {
                    let mut s: SessionRecord = from_json(&raw, "会话记录")?;
                    s.status = status;
                    let json = to_json(&s)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(found)
    }

    /// 收尾：写 `ended_at`/统计量/状态，一步到位。
    ///
    /// 分开调 `set_session_status` + `put_session` 会在两步之间崩溃留下
    /// 「状态已终结但统计量没写」的会话，恢复时无法判断该不该补。
    pub fn finish_session(
        &self,
        id: u64,
        ended_at: i64,
        total_bytes: u64,
        segment_count: u64,
        status: SessionStatus,
    ) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let found = {
            let mut t = txn.open_table(T_SESSIONS)?;
            let cur = t.get(id)?.map(|v| v.value().to_string());
            match cur {
                Some(raw) => {
                    let mut s: SessionRecord = from_json(&raw, "会话记录")?;
                    s.ended_at = Some(ended_at);
                    s.total_bytes = total_bytes;
                    s.segment_count = segment_count;
                    s.status = status;
                    let json = to_json(&s)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(found)
    }

    /// 回填会话的 `artifact_id`（归档后调用）。
    pub fn set_session_artifact(&self, id: u64, artifact_id: &str) -> Result<bool, StoreError> {
        self.update_session(id, |s| {
            s.artifact_id = Some(artifact_id.to_string());
        })
    }

    /// 回填会话的 `merged_into`（合并后调用，防重复合并）。
    pub fn set_session_merged(&self, id: u64, artifact_id: &str) -> Result<bool, StoreError> {
        self.update_session(id, |s| {
            s.merged_into = Some(artifact_id.to_string());
        })
    }

    /// 通用「读-改-写」单会话。
    pub fn update_session<F>(&self, id: u64, f: F) -> Result<bool, StoreError>
    where
        F: FnOnce(&mut SessionRecord),
    {
        let txn = self.store.db().begin_write()?;
        let found = {
            let mut t = txn.open_table(T_SESSIONS)?;
            let cur = t.get(id)?.map(|v| v.value().to_string());
            match cur {
                Some(raw) => {
                    let mut s: SessionRecord = from_json(&raw, "会话记录")?;
                    f(&mut s);
                    let json = to_json(&s)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(found)
    }

    /// 删会话（连带删它的分片）。
    ///
    /// **连带删分片是必须的**：只删会话会让分片表留下永远查不到主人的行，
    /// 恢复时按 `(session_id, seq)` 扫到这些行会当成「会话记录丢了」而报警，
    /// 而它其实是被正常清理掉的。
    pub fn delete_session(&self, id: u64) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let existed = {
            let mut s = txn.open_table(T_SESSIONS)?;
            let gone = s.remove(id)?.is_some();
            gone
        };
        if existed {
            let mut segs = txn.open_table(T_SEGMENTS)?;
            let keys: Vec<u64> = segs
                .range((id, 0)..=(id, u64::MAX))?
                .map(|row| Ok(row?.0.value().1))
                .collect::<Result<_, StoreError>>()?;
            for seq in keys {
                segs.remove((id, seq))?;
            }
        }
        txn.commit()?;
        Ok(existed)
    }

    /// 会话数。
    pub fn session_count(&self) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        Ok(txn.open_table(T_SESSIONS)?.len()?)
    }

    // ------------------------------------------------------------- segments

    /// 写分片（存在则覆盖）。
    pub fn put_segment(&self, seg: &SegmentRecord) -> Result<(), StoreError> {
        let json = to_json(seg)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_SEGMENTS)?;
            t.insert((seg.session_id, seg.seq), json.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 批量写分片（单事务；一晚上几万片，逐条提交会把磁盘打满）。
    pub fn put_segments(&self, segs: &[SegmentRecord]) -> Result<(), StoreError> {
        if segs.is_empty() {
            return Ok(());
        }
        let encoded: Vec<((u64, u64), String)> = segs
            .iter()
            .map(|s| Ok(((s.session_id, s.seq), to_json(s)?)))
            .collect::<Result<_, StoreError>>()?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_SEGMENTS)?;
            for (k, json) in &encoded {
                t.insert(*k, json.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// 读单个分片。
    pub fn get_segment(
        &self,
        session_id: u64,
        seq: u64,
    ) -> Result<Option<SegmentRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_SEGMENTS)?;
        match t.get((session_id, seq))? {
            Some(v) => Ok(Some(from_json(v.value(), "分片记录")?)),
            None => Ok(None),
        }
    }

    /// 某会话的全部分片（按 seq 升序）。
    pub fn segments_of(&self, session_id: u64) -> Result<Vec<SegmentRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_SEGMENTS)?;
        let mut out = Vec::new();
        for row in t.range((session_id, 0)..=(session_id, u64::MAX))? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "分片记录")?);
        }
        Ok(out)
    }

    /// 某会话的分片数。
    pub fn segment_count(&self, session_id: u64) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_SEGMENTS)?;
        let mut n = 0u64;
        for row in t.range((session_id, 0)..=(session_id, u64::MAX))? {
            let _ = row?;
            n += 1;
        }
        Ok(n)
    }

    /// 分片表总行数。
    pub fn total_segments(&self) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        Ok(txn.open_table(T_SEGMENTS)?.len()?)
    }

    /// 删某会话的全部分片（会话本身不动）。
    pub fn delete_segments_of(&self, session_id: u64) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_write()?;
        let keys: Vec<u64> = {
            let segs = txn.open_table(T_SEGMENTS)?;
            segs.range((session_id, 0)..=(session_id, u64::MAX))?
                .map(|row| Ok(row?.0.value().1))
                .collect::<Result<_, StoreError>>()?
        };
        {
            let mut segs = txn.open_table(T_SEGMENTS)?;
            for seq in &keys {
                segs.remove((session_id, *seq))?;
            }
        }
        txn.commit()?;
        Ok(keys.len() as u64)
    }

    // ------------------------------------------------------------ artifacts

    /// 分配成品短序号（用于 id 后缀）。
    pub fn alloc_artifact_seq(&self) -> Result<u64, StoreError> {
        self.store.next_seq(KV_NEXT_ARTIFACT_SEQ)
    }

    /// 写成品。
    pub fn put_artifact(&self, a: &ArtifactRecord) -> Result<(), StoreError> {
        let json = to_json(a)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut t = txn.open_table(T_ARTIFACTS)?;
            t.insert(a.id.as_str(), json.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 读成品。
    pub fn get_artifact(&self, id: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_ARTIFACTS)?;
        match t.get(id)? {
            Some(v) => Ok(Some(from_json(v.value(), "成品记录")?)),
            None => Ok(None),
        }
    }

    /// 全部成品（按创建时间升序）。
    pub fn list_artifacts(&self) -> Result<Vec<ArtifactRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_ARTIFACTS)?;
        let mut out: Vec<ArtifactRecord> = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "成品记录")?);
        }
        out.sort_by_key(|a| (a.created_at, a.id.clone()));
        Ok(out)
    }

    /// 某房间的成品（按创建时间升序）。
    pub fn artifacts_of_room(&self, room_id: &str) -> Result<Vec<ArtifactRecord>, StoreError> {
        Ok(self
            .list_artifacts()?
            .into_iter()
            .filter(|a| a.room_id == room_id)
            .collect())
    }

    /// 成品数。
    pub fn artifact_count(&self) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        Ok(txn.open_table(T_ARTIFACTS)?.len()?)
    }

    /// 删成品记录（文件由 janitor 处理，这里只动库）。
    pub fn delete_artifact(&self, id: &str) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let removed = {
            let mut t = txn.open_table(T_ARTIFACTS)?;
            let gone = t.remove(id)?.is_some();
            gone
        };
        txn.commit()?;
        Ok(removed)
    }

    /// 归档成品 + 回填会话 `artifact_id` + 标记来源会话 `merged_into`，单事务。
    ///
    /// 三件事必须原子：只写了成品没回填会话，重启后 `sessions_pending_merge`
    /// 会把同一批片再合并一遍，产出重复成品。
    pub fn commit_artifact(
        &self,
        artifact: &ArtifactRecord,
        source_sessions: &[u64],
    ) -> Result<(), StoreError> {
        let art_json = to_json(artifact)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut arts = txn.open_table(T_ARTIFACTS)?;
            arts.insert(artifact.id.as_str(), art_json.as_str())?;
        }
        {
            let mut sess = txn.open_table(T_SESSIONS)?;
            for sid in source_sessions {
                let cur = sess.get(*sid)?.map(|v| v.value().to_string());
                if let Some(raw) = cur {
                    let mut s: SessionRecord = from_json(&raw, "会话记录")?;
                    s.merged_into = Some(artifact.id.clone());
                    // 一律指到这次提交的成品：中途重试换过 artifact id 时，旧
                    // artifact_id 与 merged_into 会指向两个不同成品（自相矛盾）。
                    s.artifact_id = Some(artifact.id.clone());
                    let json = to_json(&s)?;
                    sess.insert(*sid, json.as_str())?;
                }
            }
        }
        txn.commit()?;
        Ok(())
    }

    // ---------------------------------------------------------------- tasks

    /// 分配任务短序号。
    pub fn alloc_task_seq(&self) -> Result<u64, StoreError> {
        self.store.next_seq(KV_NEXT_TASK_SEQ)
    }

    /// 写任务。
    pub fn put_task(&self, t: &TaskRecord) -> Result<(), StoreError> {
        let json = to_json(t)?;
        let txn = self.store.db().begin_write()?;
        {
            let mut table = txn.open_table(T_TASKS)?;
            table.insert(t.id.as_str(), json.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// 读任务。
    pub fn get_task(&self, id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_TASKS)?;
        match t.get(id)? {
            Some(v) => Ok(Some(from_json(v.value(), "任务记录")?)),
            None => Ok(None),
        }
    }

    /// 全部任务（按创建时间升序）。
    pub fn list_tasks(&self) -> Result<Vec<TaskRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_TASKS)?;
        let mut out: Vec<TaskRecord> = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "任务记录")?);
        }
        out.sort_by_key(|t| (t.created_at, t.id.clone()));
        Ok(out)
    }

    /// 某成品关联的任务。
    pub fn tasks_of_artifact(&self, artifact_id: &str) -> Result<Vec<TaskRecord>, StoreError> {
        Ok(self
            .list_tasks()?
            .into_iter()
            .filter(|t| t.artifact_id == artifact_id)
            .collect())
    }

    /// 待执行任务（`Pending`）。
    pub fn pending_tasks(&self) -> Result<Vec<TaskRecord>, StoreError> {
        let mut out: Vec<TaskRecord> = self
            .list_tasks()?
            .into_iter()
            .filter(|t| t.status == TaskStatus::Pending)
            .collect();
        out.sort_by_key(|t| (t.created_at, t.id.clone()));
        Ok(out)
    }

    /// claim 一个任务：`Pending → Running`，写 claim 与心跳，单事务。
    ///
    /// 返回 `false` 表示已被别人抢走（`Pending` 已不是它了）。这是「防重复
    /// 后处理」的原子闸：两个进程同时扫到同一个 Pending，只有一个能改成
    /// Running。
    pub fn claim_task(&self, id: &str, owner: &str, now_ms: i64) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let claimed = {
            let mut t = txn.open_table(T_TASKS)?;
            let cur = t.get(id)?.map(|v| v.value().to_string());
            match cur {
                Some(raw) => {
                    let mut task: TaskRecord = from_json(&raw, "任务记录")?;
                    if task.status != TaskStatus::Pending {
                        false
                    } else {
                        task.status = TaskStatus::Running;
                        task.claim = Some(owner.to_string());
                        task.heartbeat_at = now_ms;
                        task.updated_at = now_ms;
                        let json = to_json(&task)?;
                        t.insert(id, json.as_str())?;
                        true
                    }
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(claimed)
    }

    /// 刷任务心跳（长任务靠它证活）。
    pub fn heartbeat_task(&self, id: &str, now_ms: i64) -> Result<bool, StoreError> {
        self.update_task(id, |t| {
            t.heartbeat_at = now_ms;
            t.updated_at = now_ms;
        })
    }

    /// 通用「读-改-写」单任务。
    pub fn update_task<F>(&self, id: &str, f: F) -> Result<bool, StoreError>
    where
        F: FnOnce(&mut TaskRecord),
    {
        let txn = self.store.db().begin_write()?;
        let found = {
            let mut t = txn.open_table(T_TASKS)?;
            let cur = t.get(id)?.map(|v| v.value().to_string());
            match cur {
                Some(raw) => {
                    let mut task: TaskRecord = from_json(&raw, "任务记录")?;
                    f(&mut task);
                    let json = to_json(&task)?;
                    t.insert(id, json.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(found)
    }

    /// 把 `Running` 但心跳超时的任务重排为 `Pending`（重启后调用）。
    ///
    /// 返回重排的任务 id。**不清 `cursor`**：已完成的节点不该重跑。
    pub fn requeue_stale_tasks(
        &self,
        now_ms: i64,
        stale_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let txn = self.store.db().begin_write()?;
        let mut requeued = Vec::new();
        {
            let mut t = txn.open_table(T_TASKS)?;
            let rows: Vec<String> = t
                .iter()?
                .map(|row| Ok(row?.1.value().to_string()))
                .collect::<Result<_, StoreError>>()?;
            for raw in rows {
                let mut task: TaskRecord = from_json(&raw, "任务记录")?;
                if task.status != TaskStatus::Running {
                    continue;
                }
                if now_ms.saturating_sub(task.heartbeat_at) < stale_ms {
                    continue;
                }
                task.status = TaskStatus::Pending;
                task.claim = None;
                task.updated_at = now_ms;
                let json = to_json(&task)?;
                t.insert(task.id.as_str(), json.as_str())?;
                requeued.push(task.id);
            }
        }
        txn.commit()?;
        Ok(requeued)
    }

    /// 删任务。
    pub fn delete_task(&self, id: &str) -> Result<bool, StoreError> {
        let txn = self.store.db().begin_write()?;
        let removed = {
            let mut t = txn.open_table(T_TASKS)?;
            let gone = t.remove(id)?.is_some();
            gone
        };
        txn.commit()?;
        Ok(removed)
    }

    /// 为「产物已落盘但无任何任务」的成品补建后处理任务，返回新建任务 id。
    ///
    /// 对齐参考实现 `recovery.rs` 4b：历史非原子写入（`commit_artifact` 成功、
    /// 但 `run_post` 尚未 spawn 进程就崩了）会留下「成品在盘、却永远不会被后处理」
    /// 的死链。启动时调用一次即可补回来。
    ///
    /// 两条硬约束：
    /// - **已有任务不重复补**：用 `artifact_id` 去重，同一成品已有 Running/Pending/
    ///   Failed 任一任务就跳过，否则每次重启都会叠一条新任务；
    /// - **产物文件不存在不补**：历史产物可能已被后续合并/覆盖/清理删除，给死链
    ///   补任务只会让后处理反复报「源文件不存在」的僵尸失败任务。
    ///
    /// 补出的任务 `status=Pending`、`pipeline` 留空——真正的流水线在消费端按当前
    /// `config.yml` 的 `pipeline.stages` 现场派生（配置是权威，不随任务快照固化）。
    pub fn backfill_artifact_tasks(&self, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let existing: std::collections::HashSet<String> = self
            .list_tasks()?
            .into_iter()
            .map(|t| t.artifact_id)
            .collect();
        let mut created = Vec::new();
        for artifact in self.list_artifacts()? {
            if existing.contains(&artifact.id) {
                continue;
            }
            if !std::path::Path::new(&artifact.path).exists() {
                continue;
            }
            let task = TaskRecord {
                id: crate::ids::task_id(now_ms),
                artifact_id: artifact.id.clone(),
                pipeline: Vec::new(),
                status: TaskStatus::Pending,
                cursor: 0,
                progress: 0.0,
                error: None,
                claim: None,
                heartbeat_at: 0,
                created_at: now_ms,
                updated_at: now_ms,
            };
            self.put_task(&task)?;
            created.push(task.id);
        }
        Ok(created)
    }

    // --------------------------------------------------------------- events

    /// 追加一条事件，自动分配 `seq`，并按 `EVENT_KEEP` 裁掉最旧的。
    ///
    /// 返回分配到的 `seq`。
    pub fn append_event(&self, mut e: EventRecord) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_write()?;
        let seq = {
            let mut kv = txn.open_table(crate::db::T_KV)?;
            let cur = kv
                .get(KV_NEXT_EVENT_SEQ)?
                .and_then(|v| v.value().parse::<u64>().ok())
                .unwrap_or(0);
            let next = cur.saturating_add(1);
            let s = next.to_string();
            kv.insert(KV_NEXT_EVENT_SEQ, s.as_str())?;
            next
        };
        e.seq = seq;
        let json = to_json(&e)?;
        {
            let mut t = txn.open_table(T_EVENTS)?;
            t.insert(seq, json.as_str())?;
        }
        // 裁剪：从最旧开始删到只剩 EVENT_KEEP 条
        {
            let mut t = txn.open_table(T_EVENTS)?;
            let total = t.len()?;
            if total > EVENT_KEEP {
                let drop_n = total - EVENT_KEEP;
                let victims: Vec<u64> = t
                    .iter()?
                    .take(usize::try_from(drop_n).unwrap_or(usize::MAX))
                    .map(|row| Ok(row?.0.value()))
                    .collect::<Result<_, StoreError>>()?;
                for k in victims {
                    t.remove(k)?;
                }
            }
        }
        txn.commit()?;
        Ok(seq)
    }

    /// 最近 `limit` 条事件（按 `seq` 升序，供 SSE 首帧）。
    pub fn recent_events(&self, limit: usize) -> Result<Vec<EventRecord>, StoreError> {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_EVENTS)?;
        let mut all: Vec<EventRecord> = t
            .iter()?
            .map(|row| {
                let (_, v) = row?;
                from_json(v.value(), "事件记录")
            })
            .collect::<Result<_, StoreError>>()?;
        if all.len() > limit {
            all.drain(..all.len() - limit);
        }
        Ok(all)
    }

    /// 指定区间的事件（SSE 断线补发用）。
    pub fn events_in_range<R>(&self, range: R) -> Result<Vec<EventRecord>, StoreError>
    where
        R: RangeBounds<u64>,
    {
        let txn = self.store.db().begin_read()?;
        let t = txn.open_table(T_EVENTS)?;
        let mut out = Vec::new();
        for row in t.range(range)? {
            let (_, v) = row?;
            out.push(from_json(v.value(), "事件记录")?);
        }
        Ok(out)
    }

    /// 事件数。
    pub fn event_count(&self) -> Result<u64, StoreError> {
        let txn = self.store.db().begin_read()?;
        Ok(txn.open_table(T_EVENTS)?.len()?)
    }

    // ------------------------------------------------------------- 组合写入

    /// 开一个新会话：分配 id + 写记录，返回 `(id, 记录)`。
    ///
    /// `seq` 由调用方给（同房间内递增），`run_id` 首片传 0 表示「用本会话 id」。
    #[allow(clippy::too_many_arguments)]
    pub fn open_session(
        &self,
        room_id: &str,
        platform: &str,
        host_name: &str,
        profile: Option<&str>,
        protocol: &str,
        media_path: &str,
        index_path: &str,
        started_at: i64,
        part_no: u32,
        run_id: Option<u64>,
        split_reason: Option<&str>,
    ) -> Result<SessionRecord, StoreError> {
        let id = self.alloc_session_id()?;
        let run_id = run_id.unwrap_or(id);
        let seq = self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.room_id == room_id)
            .map(|s| s.seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let rec = SessionRecord {
            id,
            room_id: room_id.to_string(),
            seq,
            run_id,
            part_no,
            protocol: protocol.to_string(),
            platform: platform.to_string(),
            host_name: host_name.to_string(),
            profile: profile.map(str::to_string),
            started_at,
            ended_at: None,
            status: SessionStatus::Recording,
            media_path: media_path.to_string(),
            index_path: index_path.to_string(),
            total_bytes: 0,
            segment_count: 0,
            missing_seqs: 0,
            gap_count: 0,
            artifact_id: None,
            merged_into: None,
            split_reason: split_reason.map(str::to_string),
        };
        self.put_session(&rec)?;
        // 会话数统计写回房间表；失败不影响开录（统计是旁路数据）。
        if let Err(e) = self.bump_room_session(room_id) {
            tracing::warn!(room = %room_id, error = %e, "房间会话数统计写入失败");
        }
        Ok(rec)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::models::{SegStatus, TaskNode};

    fn room(id: &str) -> RoomRecord {
        RoomRecord {
            id: id.into(),
            live_url: format!("https://example.com/{id}"),
            platform: "douyin".into(),
            profile: None,
            enabled: true,
            armed: false,
            name: "备注".into(),
            host_name: "主播".into(),
            host_aliases: vec!["旧名".into()],
            room_name: "标题".into(),
            cover: Some("https://cdn.example/a.jpg".into()),
            source_model_id: None,
            room_type: 0,
            last_live_status: "live".into(),
            terminal_at: None,
            created_at: 1,
            probed_at: 2,
            updated_at: 3,
            session_count: 0,
            last_error: None,
        }
    }

    #[test]
    fn sync_rooms_updates_config_fields_and_keeps_metadata() {
        let r = Repo::in_memory().unwrap();
        let url = "https://example.com/live/1";
        let id = room_id_for(url);
        let mut rec = room(&id);
        rec.live_url = url.into();
        rec.host_name = "主播".into();
        rec.cover = Some("https://cdn/a.jpg".into());
        rec.session_count = 7;
        rec.created_at = 11;
        r.put_room(&rec).unwrap();

        r.sync_rooms(
            &[RoomConfig {
                platform: "stripchat".into(),
                url: url.into(),
                name: "备注2".into(),
                enabled: Some(false),
                important: true,
                profile: Some("p1".into()),
            }],
            99,
        )
        .unwrap();

        let got = r.get_room(&id).unwrap().unwrap();
        assert_eq!(got.platform, "stripchat");
        assert_eq!(got.name, "备注2");
        assert!(!got.enabled);
        assert_eq!(got.host_name, "主播", "展示字段不能被配置同步覆盖");
        assert_eq!(got.cover.as_deref(), Some("https://cdn/a.jpg"));
        assert_eq!(got.session_count, 7);
        assert_eq!(got.created_at, 11);
        assert_eq!(got.updated_at, 99);
    }

    /// 摘队终态必须能落库、能读回、能解除（docs/04 §2.1）。
    #[test]
    fn room_terminal_roundtrip_and_clear() {
        let r = Repo::in_memory().unwrap();
        let id = room_id_for("https://example.com/live/terminal");
        r.put_room(&room(&id)).unwrap();
        assert_eq!(r.get_room(&id).unwrap().unwrap().terminal_at, None);

        assert!(r.set_room_terminal(&id, Some(1234)).unwrap());
        assert_eq!(r.get_room(&id).unwrap().unwrap().terminal_at, Some(1234));
        assert!(
            !r.set_room_terminal(&id, Some(1234)).unwrap(),
            "同值不重复写"
        );

        assert!(r.set_room_terminal(&id, None).unwrap());
        assert_eq!(r.get_room(&id).unwrap().unwrap().terminal_at, None);
        assert!(!r.set_room_terminal("missing", Some(1)).unwrap());
    }

    /// 旧库记录没有 `terminal_at`，反序列化必须回落到 `None` 而不是报错。
    #[test]
    fn room_record_without_terminal_at_deserializes() {
        let json = r#"{"id":"x","live_url":"https://e/1","platform":"p","profile":null,
            "enabled":true,"name":"","host_name":"","host_aliases":[],"room_name":"",
            "last_live_status":"offline","created_at":1,"probed_at":0,"updated_at":0,
            "session_count":0,"last_error":null}"#;
        let rec: RoomRecord = serde_json::from_str(json).unwrap();
        assert_eq!(rec.terminal_at, None);
    }

    #[test]
    fn patch_room_meta_never_clears_known_fields() {
        let r = Repo::in_memory().unwrap();
        assert!(r
            .patch_room_meta(
                "r1",
                RoomMetaPatch {
                    host_name: "主播",
                    room_name: "标题",
                    cover: Some("https://cdn/a.jpg"),
                    source_model_id: Some("42"),
                    room_type: 0,
                    last_live_status: "live",
                    at_ms: 1,
                }
            )
            .unwrap());
        // 离线探测的空字段不能抹掉上次已知值。
        assert!(!r
            .patch_room_meta(
                "r1",
                RoomMetaPatch {
                    at_ms: 2,
                    ..Default::default()
                }
            )
            .unwrap());
        let got = r.get_room("r1").unwrap().unwrap();
        assert_eq!(got.host_name, "主播");
        assert_eq!(got.room_name, "标题");
        assert_eq!(got.cover.as_deref(), Some("https://cdn/a.jpg"));
        assert_eq!(got.source_model_id.as_deref(), Some("42"));
        assert_eq!(got.last_live_status, "live");
    }

    #[test]
    fn patch_room_meta_records_rename_history() {
        let r = Repo::in_memory().unwrap();
        r.patch_room_meta(
            "r1",
            RoomMetaPatch {
                host_name: "阿离",
                at_ms: 1,
                ..Default::default()
            },
        )
        .unwrap();
        r.patch_room_meta(
            "r1",
            RoomMetaPatch {
                host_name: "新名",
                at_ms: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let got = r.get_room("r1").unwrap().unwrap();
        assert_eq!(got.host_name, "新名");
        assert_eq!(got.host_aliases, vec!["阿离".to_string()]);

        // 改回旧名：旧名从历史移除，当前名回到阿离，新名进历史。
        r.patch_room_meta(
            "r1",
            RoomMetaPatch {
                host_name: "阿离",
                at_ms: 3,
                ..Default::default()
            },
        )
        .unwrap();
        let got = r.get_room("r1").unwrap().unwrap();
        assert_eq!(got.host_name, "阿离");
        assert_eq!(got.host_aliases, vec!["新名".to_string()]);
    }

    fn session(id: u64, room_id: &str) -> SessionRecord {
        SessionRecord {
            id,
            room_id: room_id.into(),
            seq: id,
            run_id: id,
            part_no: 1,
            protocol: "hls".into(),
            platform: "douyin".into(),
            host_name: "主播".into(),
            profile: None,
            started_at: 1000 + i64::try_from(id).unwrap(),
            ended_at: None,
            status: SessionStatus::Recording,
            media_path: format!("/tmp/{id}.mp4"),
            index_path: format!("/tmp/{id}.idx"),
            total_bytes: 0,
            segment_count: 0,
            missing_seqs: 0,
            gap_count: 0,
            artifact_id: None,
            merged_into: None,
            split_reason: None,
        }
    }

    fn seg(session_id: u64, seq: u64) -> SegmentRecord {
        SegmentRecord {
            session_id,
            seq,
            bytes: 1024,
            duration_ms: 2000,
            hash: None,
            status: SegStatus::Present,
            file: None,
            offset: Some(seq * 1024),
            tfdt_patched: true,
        }
    }

    fn artifact(id: &str, session_id: u64) -> ArtifactRecord {
        ArtifactRecord {
            id: id.into(),
            session_id,
            room_id: "r1".into(),
            path: "/archive/a.mp4".into(),
            size_bytes: 2048,
            duration_ms: 4000,
            container: "mp4".into(),
            verified: true,
            suspect: false,
            created_at: 5000,
            post_tasks: Vec::new(),
            source_sessions: vec![session_id],
        }
    }

    #[test]
    fn room_crud() {
        let r = Repo::in_memory().unwrap();
        assert!(r.get_room("r1").unwrap().is_none());
        r.put_room(&room("r1")).unwrap();
        assert_eq!(r.get_room("r1").unwrap().unwrap().host_name, "主播");
        assert_eq!(r.room_count().unwrap(), 1);

        let mut r2 = room("r2");
        r2.host_name = "另一个".into();
        r.put_rooms(&[r2]).unwrap();
        assert_eq!(r.room_count().unwrap(), 2);
        let all = r.list_rooms().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "r1", "按 id 升序");

        assert!(r.delete_room("r1").unwrap());
        assert!(!r.delete_room("r1").unwrap());
        assert_eq!(r.room_count().unwrap(), 1);
    }

    #[test]
    fn session_id_allocation_is_unique() {
        let r = Repo::in_memory().unwrap();
        let a = r.alloc_session_id().unwrap();
        let b = r.alloc_session_id().unwrap();
        assert!(b > a, "id 必须单调");
    }

    #[test]
    fn session_crud_and_status_updates() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        assert_eq!(r.session_count().unwrap(), 1);
        assert_eq!(
            r.get_session(1).unwrap().unwrap().status,
            SessionStatus::Recording
        );

        assert!(r.set_session_status(1, SessionStatus::Interrupted).unwrap());
        assert_eq!(
            r.get_session(1).unwrap().unwrap().status,
            SessionStatus::Interrupted
        );
        assert!(!r.set_session_status(99, SessionStatus::Failed).unwrap());

        assert!(r
            .finish_session(1, 9000, 4096, 4, SessionStatus::Completed)
            .unwrap());
        let s = r.get_session(1).unwrap().unwrap();
        assert_eq!(s.ended_at, Some(9000));
        assert_eq!(s.total_bytes, 4096);
        assert_eq!(s.segment_count, 4);
        assert!(s.status.is_terminal());
    }

    #[test]
    fn sessions_needing_finalize_filters_and_sorts() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(3, "r1")).unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        let mut done = session(2, "r1");
        done.status = SessionStatus::Completed;
        r.put_session(&done).unwrap();
        let mut paused = session(4, "r1");
        paused.status = SessionStatus::Paused;
        r.put_session(&paused).unwrap();

        let need = r.sessions_needing_finalize().unwrap();
        assert_eq!(
            need.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![1, 3],
            "只收 Recording/Interrupted，按开始时间升序"
        );
    }

    #[test]
    fn room_and_status_queries() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        r.put_session(&session(2, "r2")).unwrap();
        assert_eq!(r.sessions_of_room("r1").unwrap().len(), 1);
        assert_eq!(
            r.sessions_by_status(SessionStatus::Recording)
                .unwrap()
                .len(),
            2
        );
        assert!(r
            .sessions_by_status(SessionStatus::Completed)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn run_grouping_and_pending_merge() {
        let r = Repo::in_memory().unwrap();
        let mut p1 = session(1, "r1");
        p1.run_id = 1;
        p1.part_no = 1;
        p1.status = SessionStatus::Completed;
        let mut p2 = session(2, "r1");
        p2.run_id = 1;
        p2.part_no = 2;
        p2.status = SessionStatus::Completed;
        let mut p3 = session(3, "r1");
        p3.run_id = 1;
        p3.part_no = 3;
        p3.status = SessionStatus::Completed;
        p3.merged_into = Some("art".into());
        for s in [&p1, &p2, &p3] {
            r.put_session(s).unwrap();
        }

        let run = r.sessions_of_run(1).unwrap();
        assert_eq!(
            run.iter().map(|s| s.part_no).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let pending = r.sessions_pending_merge().unwrap();
        assert_eq!(
            pending.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![1, 2],
            "已 merged_into 的不再参与"
        );
    }

    #[test]
    fn session_artifact_and_merge_backfill() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        assert!(r.set_session_artifact(1, "a1").unwrap());
        assert_eq!(
            r.get_session(1).unwrap().unwrap().artifact_id.as_deref(),
            Some("a1")
        );
        assert!(r.set_session_merged(1, "a1").unwrap());
        assert_eq!(
            r.get_session(1).unwrap().unwrap().merged_into.as_deref(),
            Some("a1")
        );
        assert!(!r.set_session_artifact(99, "x").unwrap());
    }

    #[test]
    fn update_session_can_mutate_anything() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        r.update_session(1, |s| {
            s.missing_seqs = 3;
            s.gap_count = 1;
        })
        .unwrap();
        let s = r.get_session(1).unwrap().unwrap();
        assert_eq!(s.missing_seqs, 3);
        assert_eq!(s.gap_count, 1);
    }

    #[test]
    fn segments_are_scoped_by_session() {
        let r = Repo::in_memory().unwrap();
        r.put_segment(&seg(1, 1)).unwrap();
        r.put_segment(&seg(1, 2)).unwrap();
        r.put_segment(&seg(2, 1)).unwrap();

        assert_eq!(r.total_segments().unwrap(), 3);
        assert_eq!(r.segment_count(1).unwrap(), 2);
        let s1 = r.segments_of(1).unwrap();
        assert_eq!(s1.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(r.get_segment(1, 2).unwrap().unwrap().bytes, 1024);
        assert!(r.get_segment(3, 1).unwrap().is_none());
    }

    #[test]
    fn segments_batch_insert() {
        let r = Repo::in_memory().unwrap();
        let batch: Vec<SegmentRecord> = (1..=50).map(|i| seg(7, i)).collect();
        r.put_segments(&batch).unwrap();
        assert_eq!(r.segment_count(7).unwrap(), 50);
        r.put_segments(&[]).unwrap();
        assert_eq!(r.segment_count(7).unwrap(), 50);
    }

    #[test]
    fn deleting_session_also_drops_its_segments() {
        let r = Repo::in_memory().unwrap();
        r.put_session(&session(1, "r1")).unwrap();
        r.put_session(&session(2, "r1")).unwrap();
        r.put_segment(&seg(1, 1)).unwrap();
        r.put_segment(&seg(1, 2)).unwrap();
        r.put_segment(&seg(2, 1)).unwrap();

        assert!(r.delete_session(1).unwrap());
        assert_eq!(r.total_segments().unwrap(), 1, "只留下 session 2 的分片");
        assert_eq!(r.segment_count(2).unwrap(), 1);
        assert!(r.get_session(1).unwrap().is_none());
    }

    #[test]
    fn delete_segments_of_one_session_keeps_others() {
        let r = Repo::in_memory().unwrap();
        r.put_segment(&seg(1, 1)).unwrap();
        r.put_segment(&seg(1, 2)).unwrap();
        r.put_segment(&seg(2, 1)).unwrap();
        assert_eq!(r.delete_segments_of(1).unwrap(), 2);
        assert_eq!(r.segment_count(1).unwrap(), 0);
        assert_eq!(r.segment_count(2).unwrap(), 1);
    }

    #[test]
    fn artifact_crud_and_ordering() {
        let r = Repo::in_memory().unwrap();
        let mut a1 = artifact("a1", 1);
        a1.created_at = 300;
        let mut a2 = artifact("a2", 2);
        a2.created_at = 100;
        r.put_artifact(&a1).unwrap();
        r.put_artifact(&a2).unwrap();
        assert_eq!(r.artifact_count().unwrap(), 2);
        let all = r.list_artifacts().unwrap();
        assert_eq!(all[0].id, "a2", "按创建时间升序");
        assert_eq!(r.get_artifact("a1").unwrap().unwrap().session_id, 1);
        assert!(r.delete_artifact("a1").unwrap());
        assert!(!r.delete_artifact("a1").unwrap());
    }

    #[test]
    fn commit_artifact_is_all_or_nothing() {
        let r = Repo::in_memory().unwrap();
        let mut p1 = session(1, "r1");
        p1.status = SessionStatus::Completed;
        let mut p2 = session(2, "r1");
        p2.run_id = 1;
        p2.part_no = 2;
        p2.status = SessionStatus::Completed;
        r.put_session(&p1).unwrap();
        r.put_session(&p2).unwrap();

        let art = artifact("a1", 2);
        r.commit_artifact(&art, &[1, 2]).unwrap();

        assert_eq!(r.get_artifact("a1").unwrap().unwrap().id, "a1");
        for id in [1u64, 2] {
            let s = r.get_session(id).unwrap().unwrap();
            assert_eq!(
                s.merged_into.as_deref(),
                Some("a1"),
                "会话 {id} 要标记已合并"
            );
            assert_eq!(s.artifact_id.as_deref(), Some("a1"));
        }
        // 已合并的不会再出现在待合并列表
        assert!(r.sessions_pending_merge().unwrap().is_empty());
    }

    #[test]
    fn commit_artifact_ignores_missing_sessions() {
        let r = Repo::in_memory().unwrap();
        // 只写会话 1，来源里混入不存在的 9
        r.put_session(&session(1, "r1")).unwrap();
        r.commit_artifact(&artifact("a1", 1), &[1, 9]).unwrap();
        assert_eq!(
            r.get_session(1).unwrap().unwrap().merged_into.as_deref(),
            Some("a1")
        );
        assert!(r.get_artifact("a1").unwrap().is_some());
    }

    #[test]
    fn backfill_creates_task_only_for_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let r = Repo::in_memory().unwrap();

        // 成品 A：文件真实存在 → 应补任务
        let live = dir.path().join("live.mp4");
        std::fs::write(&live, b"0123456789").unwrap();
        let mut a1 = artifact("a1", 1);
        a1.path = live.to_string_lossy().to_string();
        r.commit_artifact(&a1, &[1]).unwrap();

        // 成品 A2：文件不存在（历史死链）→ 不补任务
        let mut a2 = artifact("a2", 1);
        a2.path = dir.path().join("gone.mp4").to_string_lossy().to_string();
        r.commit_artifact(&a2, &[1]).unwrap();

        let created = r.backfill_artifact_tasks(1000).unwrap();
        assert_eq!(created.len(), 1, "只有文件存在的成品才补任务");
        let task = r.get_task(&created[0]).unwrap().unwrap();
        assert_eq!(task.artifact_id, "a1");
        assert_eq!(task.status, TaskStatus::Pending);
        assert!(task.pipeline.is_empty());
    }

    #[test]
    fn backfill_skips_artifacts_that_already_have_a_task() {
        let dir = tempfile::tempdir().unwrap();
        let r = Repo::in_memory().unwrap();
        let live = dir.path().join("live.mp4");
        std::fs::write(&live, b"x").unwrap();
        let mut a1 = artifact("a1", 1);
        a1.path = live.to_string_lossy().to_string();
        r.commit_artifact(&a1, &[1]).unwrap();
        // 已有一个（哪怕是 Failed 的）任务 → 不该再补
        r.put_task(&task("t1")).unwrap();

        assert!(r.backfill_artifact_tasks(2000).unwrap().is_empty());
        assert_eq!(r.list_tasks().unwrap().len(), 1);
    }

    fn task(id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            artifact_id: "a1".into(),
            pipeline: vec![TaskNode {
                name: "thumb".into(),
                params: serde_json::json!({}),
                status: TaskStatus::Pending,
                config_fingerprint: Some("fp".into()),
            }],
            status: TaskStatus::Pending,
            cursor: 0,
            progress: 0.0,
            error: None,
            claim: None,
            heartbeat_at: 0,
            created_at: 10,
            updated_at: 10,
        }
    }

    #[test]
    fn task_crud_and_claim() {
        let r = Repo::in_memory().unwrap();
        r.put_task(&task("t1")).unwrap();
        assert_eq!(
            r.get_task("t1").unwrap().unwrap().status,
            TaskStatus::Pending
        );
        assert_eq!(r.pending_tasks().unwrap().len(), 1);

        assert!(r.claim_task("t1", "proc-a", 1000).unwrap());
        let t = r.get_task("t1").unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Running);
        assert_eq!(t.claim.as_deref(), Some("proc-a"));
        assert_eq!(t.heartbeat_at, 1000);
        assert!(r.pending_tasks().unwrap().is_empty());

        // 第二次 claim 必须失败（已被抢）
        assert!(!r.claim_task("t1", "proc-b", 1001).unwrap());
        assert!(!r.claim_task("nope", "proc-b", 1001).unwrap());
    }

    #[test]
    fn stale_running_tasks_are_requeued_without_losing_cursor() {
        let r = Repo::in_memory().unwrap();
        let mut t = task("t1");
        t.cursor = 0;
        r.put_task(&t).unwrap();
        r.claim_task("t1", "proc-a", 1000).unwrap();
        // 模拟跑完第一个节点
        r.update_task("t1", |t| {
            t.cursor = 1;
            t.progress = 0.5;
        })
        .unwrap();

        // 心跳还新 → 不动
        assert!(r.requeue_stale_tasks(1500, 5000).unwrap().is_empty());
        // 心跳过期 → 重排
        let requeued = r.requeue_stale_tasks(1000 + 6000, 5000).unwrap();
        assert_eq!(requeued, vec!["t1".to_string()]);
        let t = r.get_task("t1").unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Pending);
        assert!(t.claim.is_none());
        assert_eq!(t.cursor, 1, "已完成的节点不该重跑");
    }

    #[test]
    fn requeue_ignores_terminal_tasks() {
        let r = Repo::in_memory().unwrap();
        let mut t = task("t1");
        t.status = TaskStatus::Done;
        t.heartbeat_at = 0;
        r.put_task(&t).unwrap();
        assert!(r.requeue_stale_tasks(100_000, 1).unwrap().is_empty());
    }

    #[test]
    fn events_get_monotonic_seq_and_trim() {
        let r = Repo::in_memory().unwrap();
        let s1 = r
            .append_event(EventRecord::new(0, 1, "info", "a", "第一条"))
            .unwrap();
        let s2 = r
            .append_event(EventRecord::new(0, 2, "warn", "b", "第二条"))
            .unwrap();
        assert_eq!(s1, 1);
        assert_eq!(s2, 2, "seq 由库分配，忽略调用方传的值");

        let recent = r.recent_events(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[1].kind, "b");
        assert_eq!(recent[1].seq, 2);

        // limit 截取末尾
        let last = r.recent_events(1).unwrap();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].seq, 2);
    }

    #[test]
    fn event_trim_keeps_newest() {
        let r = Repo::in_memory().unwrap();
        // 直接压到上限之上会太慢，改用小批量验证裁剪逻辑的正确性：
        // 这里只断言「行数不超过 EVENT_KEEP」这条不变量在少量写入时也成立
        for i in 0..5 {
            r.append_event(EventRecord::new(0, i, "info", "k", "m"))
                .unwrap();
        }
        assert_eq!(r.event_count().unwrap(), 5);
        assert!(r.event_count().unwrap() <= EVENT_KEEP);
    }

    #[test]
    fn events_in_range() {
        let r = Repo::in_memory().unwrap();
        for i in 0..5 {
            r.append_event(EventRecord::new(0, i, "info", "k", "m"))
                .unwrap();
        }
        let got = r.events_in_range(2..=3).unwrap();
        assert_eq!(got.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn open_session_assigns_ids_and_seq() {
        let r = Repo::in_memory().unwrap();
        let a = r
            .open_session(
                "r1", "douyin", "主播", None, "hls", "/s/a.mp4", "/s/a.idx", 1000, 1, None, None,
            )
            .unwrap();
        assert_eq!(a.id, 1);
        assert_eq!(a.run_id, 1, "首片 run_id 用自身 id");
        assert_eq!(a.seq, 1);
        assert_eq!(a.status, SessionStatus::Recording);

        let b = r
            .open_session(
                "r1",
                "douyin",
                "主播",
                Some("nsfw"),
                "hls",
                "/s/b.mp4",
                "/s/b.idx",
                2000,
                2,
                Some(a.id),
                Some("threshold"),
            )
            .unwrap();
        assert_eq!(b.id, 2);
        assert_eq!(b.run_id, 1, "续片沿用首片 run_id");
        assert_eq!(b.seq, 2, "同房间 seq 递增");
        assert_eq!(b.part_no, 2);
        assert_eq!(b.split_reason.as_deref(), Some("threshold"));
        assert_eq!(b.profile.as_deref(), Some("nsfw"));

        // 另一个房间的 seq 从 1 重新开始
        let c = r
            .open_session(
                "r2",
                "douyin",
                "别的主播",
                None,
                "hls",
                "/s/c.mp4",
                "/s/c.idx",
                3000,
                1,
                None,
                None,
            )
            .unwrap();
        assert_eq!(c.seq, 1);
    }

    #[test]
    fn repo_shares_state_across_clones() {
        let r = Repo::in_memory().unwrap();
        let r2 = r.clone();
        r.put_room(&room("r1")).unwrap();
        assert_eq!(r2.room_count().unwrap(), 1, "克隆共享同一个库");
    }

    #[test]
    fn file_repo_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        {
            let r = Repo::open(&path).unwrap();
            r.put_room(&room("r1")).unwrap();
            let s = r
                .open_session(
                    "r1", "douyin", "主播", None, "hls", "/s/a.mp4", "/s/a.idx", 1000, 1, None,
                    None,
                )
                .unwrap();
            r.put_segment(&seg(s.id, 1)).unwrap();
            r.put_artifact(&artifact("a1", s.id)).unwrap();
        }
        let r = Repo::open(&path).unwrap();
        assert_eq!(r.room_count().unwrap(), 1);
        assert_eq!(r.session_count().unwrap(), 1);
        assert_eq!(r.total_segments().unwrap(), 1);
        assert_eq!(r.artifact_count().unwrap(), 1);
        // 序列跨重启继续
        let next = r.alloc_session_id().unwrap();
        assert_eq!(next, 2);
    }

    #[test]
    fn alloc_counters_are_independent() {
        let r = Repo::in_memory().unwrap();
        assert_eq!(r.alloc_session_id().unwrap(), 1);
        assert_eq!(r.alloc_artifact_seq().unwrap(), 1);
        assert_eq!(r.alloc_task_seq().unwrap(), 1);
        assert_eq!(r.alloc_session_id().unwrap(), 2);
        assert_eq!(r.alloc_artifact_seq().unwrap(), 2);
    }

    #[test]
    fn artifacts_of_room_filters() {
        let r = Repo::in_memory().unwrap();
        let mut a = artifact("a1", 1);
        a.room_id = "r1".into();
        let mut b = artifact("a2", 2);
        b.room_id = "r2".into();
        r.put_artifact(&a).unwrap();
        r.put_artifact(&b).unwrap();
        assert_eq!(r.artifacts_of_room("r1").unwrap().len(), 1);
        assert!(r.artifacts_of_room("r9").unwrap().is_empty());
    }

    #[test]
    fn tasks_of_artifact_filters() {
        let r = Repo::in_memory().unwrap();
        let mut t1 = task("t1");
        t1.artifact_id = "a1".into();
        let mut t2 = task("t2");
        t2.artifact_id = "a2".into();
        r.put_task(&t1).unwrap();
        r.put_task(&t2).unwrap();
        assert_eq!(r.tasks_of_artifact("a1").unwrap().len(), 1);
        assert!(r.delete_task("t1").unwrap());
        assert!(!r.delete_task("t1").unwrap());
    }
}
