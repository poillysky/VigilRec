//! 房间运行态注册表：内存运行态 + redb `rooms` 表的离线展示缓存。

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::types::RoomRuntimeView;

/// 房间运行态注册表。
///
/// 按 `room_id` 存；未登记的默认 `Idle`/`unknown`。**刻意不做清理**：房间删了
/// 之后残留一条 `Idle` 记录只占几十字节，而「删房间时顺手清运行态」要在
/// 三个写入点各加一次同步，漏一处就会在列表里看到幽灵房间。
#[derive(Debug, Default)]
pub struct RuntimeRegistry {
    rooms: Mutex<std::collections::BTreeMap<String, RoomRuntimeView>>,
    /// 房间「上次已知」的主播名/标题/封面原 URL，落盘到 `data/room_meta.json`。
    ///
    /// 运行态是内存态，进程重启或平台临时不可达时这些字段会丢，列表就退化成
    /// 房间 id/链接。持久化一份只读缓存后，离线房间仍能显示主播名和头像。
    meta: Mutex<std::collections::BTreeMap<String, RoomMeta>>,
    /// 落盘仓储（redb `rooms` 表）。未接入时只保留内存缓存（单测/纯 API 模式）。
    store: Mutex<Option<Arc<vigilrec_state::repo::Repo>>>,
}

/// 离线展示用的房间元数据（只存展示字段，不存任何凭据）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomMeta {
    /// 主播名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_name: String,
    /// 历次用过的旧主播名（不含当前名）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_aliases: Vec<String>,
    /// 房间标题。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room_name: String,
    /// 封面原 URL（前端仍走 `/api/cover`，可命中磁盘图缓存）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// 上次已知的直播状态（`LiveStatus::as_str()` 线上值）。
    ///
    /// 重启后首屏没有探测结果，若 `live_status` 为空前端会停在「检测中…」。
    /// 缓存一份只读状态即可先用上次结果渲染，下一轮探测会自然纠正。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_live_status: String,
    /// 平台内部 ID（`RoomRecord.source_model_id`），重启后照旧按 ID 查询。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_model_id: Option<String>,
    /// 平台侧房间类型（鲍鱼枚举：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级）。
    #[serde(default)]
    pub room_type: i64,
}

impl RuntimeRegistry {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 接入状态库：把 `rooms` 表加载进内存缓存（首屏直接可用）。
    pub fn attach_repo(&self, repo: Arc<vigilrec_state::repo::Repo>) {
        self.reload_meta_from_store(&repo);
        *self.store.lock() = Some(repo);
    }

    /// 旧版 `room_meta.json` 一次性迁移：只填空记录，不覆盖表中已有数据。
    pub fn import_legacy_meta(&self, path: &Path) {
        let Some(repo) = self.store.lock().clone() else {
            return;
        };
        let Ok(raw) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<std::collections::BTreeMap<String, RoomMeta>>(&raw)
        else {
            tracing::warn!(path = %path.display(), "旧房间元数据缓存解析失败，跳过迁移");
            return;
        };
        let now = vigilrec_config::clock::wall_ms();
        let mut seeded = 0usize;
        for (id, m) in &map {
            match repo.seed_room_meta(
                id,
                &m.host_name,
                &m.room_name,
                m.cover.as_deref(),
                &m.last_live_status,
                now,
            ) {
                Ok(true) => seeded += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!(room = %id, error = %e, "旧房间元数据迁移失败"),
            }
        }
        if seeded > 0 {
            self.reload_meta_from_store(&repo);
            tracing::info!(seeded, "旧房间元数据已迁移到 rooms 表");
        }
    }

    fn reload_meta_from_store(&self, repo: &vigilrec_state::repo::Repo) {
        let Ok(rooms) = repo.list_rooms() else {
            return;
        };
        let mut meta = self.meta.lock();
        meta.clear();
        for r in rooms {
            meta.insert(
                r.id,
                RoomMeta {
                    host_name: r.host_name,
                    host_aliases: r.host_aliases,
                    room_name: r.room_name,
                    cover: r.cover,
                    last_live_status: r.last_live_status,
                    source_model_id: r.source_model_id,
                    room_type: r.room_type,
                },
            );
        }
    }

    /// 读一个房间的运行态（未登记返回默认值）。
    ///
    /// 展示字段为空时用持久缓存兜底：平台离线/进程刚重启时列表仍显示主播名和头像。
    pub fn get(&self, room_id: &str) -> RoomRuntimeView {
        let mut v = self.rooms.lock().get(room_id).cloned().unwrap_or_default();
        if let Some(m) = self.meta.lock().get(room_id) {
            if v.host_name.is_empty() {
                v.host_name.clone_from(&m.host_name);
            }
            if v.room_name.is_empty() {
                v.room_name.clone_from(&m.room_name);
            }
            if v.cover.is_none() {
                v.cover.clone_from(&m.cover);
            }
            // 首屏状态回填：只在内存态尚未探测过时用上次结果，避免旧状态
            // 覆盖本轮已刷新的值。
            if v.live_status.is_empty() {
                v.live_status.clone_from(&m.last_live_status);
            }
            if v.source_model_id.is_none() {
                v.source_model_id.clone_from(&m.source_model_id);
            }
            // 房间类型同样只在运行态尚无值时回填：探测会写内存态，持久缓存
            // 只服务「刚重启还没探到」的首屏。
            if v.room_type == 0 && m.room_type != 0 {
                v.room_type = m.room_type;
            }
        }
        // `online`/`online_kind` 是 `live_status` 的派生视图，统一在这里归一化，
        // 引擎与缓存回填两条路径都得到一致的两级状态。
        Self::normalize(v)
    }

    /// 把 `live_status` 派生出的两级状态补齐（`online` / `online_kind`）。
    fn normalize(mut v: RoomRuntimeView) -> RoomRuntimeView {
        if let Some(status) = vigilrec_sources::LiveStatus::parse(&v.live_status) {
            let kind = status.online_kind();
            v.online = kind.is_some();
            // 门票房的细分（积分 `point` vs 门票 `ticket`）由引擎写进 `online_kind`；
            // 这里只在不是这种细分时才用 status 派生的默认值覆盖，否则会把引擎
            // 写入的 `point` 冲回 `ticket`。
            if v.online_kind != "point" {
                v.online_kind = kind.map(|k| k.as_str().to_string()).unwrap_or_default();
            }
        }
        v
    }

    /// 覆盖写。
    pub fn set(&self, room_id: impl Into<String>, view: RoomRuntimeView) {
        let id = room_id.into();
        self.remember(&id, &view);
        self.rooms.lock().insert(id, view);
    }

    /// 改一个房间（不存在则从默认值起改）。
    pub fn update<F>(&self, room_id: &str, f: F)
    where
        F: FnOnce(&mut RoomRuntimeView),
    {
        let view = {
            let mut g = self.rooms.lock();
            let entry = g.entry(room_id.to_string()).or_default();
            f(entry);
            entry.clone()
        };
        self.remember(room_id, &view);
    }

    /// 删除。
    pub fn remove(&self, room_id: &str) -> bool {
        // 刻意保留 `meta`：房间删了再加回来，离线时还能直接显示名字/头像。
        self.rooms.lock().remove(room_id).is_some()
    }

    /// 全部条目。
    pub fn snapshot(&self) -> std::collections::BTreeMap<String, RoomRuntimeView> {
        let raw = self.rooms.lock().clone();
        raw.into_iter()
            .map(|(id, v)| (id, Self::normalize(v)))
            .collect()
    }

    /// 某房间的历史主播名（不含当前名）。
    pub fn host_aliases(&self, room_id: &str) -> Vec<String> {
        self.meta
            .lock()
            .get(room_id)
            .map(|m| m.host_aliases.clone())
            .unwrap_or_default()
    }

    /// 把展示字段写进内存缓存与 redb `rooms` 表；有变化才写（探测高频）。
    ///
    /// **空字段不覆盖上次已知值**：离线房间的探测拿不到封面/标题，若把空值写进
    /// 表，重启后就会退化成占位图——而这份数据存在的意义正是离线时还能显示。
    fn remember(&self, room_id: &str, view: &RoomRuntimeView) {
        let cover = view.cover.clone().filter(|c| !c.trim().is_empty());
        let status = view.live_status.trim();
        let source_model_id = view
            .source_model_id
            .clone()
            .filter(|s| !s.trim().is_empty());
        if view.host_name.is_empty()
            && view.room_name.is_empty()
            && cover.is_none()
            && status.is_empty()
            && source_model_id.is_none()
        {
            return;
        }
        let (changed, stored_status) = {
            let mut meta = self.meta.lock();
            let e = meta.entry(room_id.to_string()).or_default();
            let mut changed = false;
            if vigilrec_state::models::record_host_name(
                &mut e.host_name,
                &mut e.host_aliases,
                &view.host_name,
            ) {
                changed = true;
            }
            if !view.room_name.is_empty() && e.room_name != view.room_name {
                e.room_name.clone_from(&view.room_name);
                changed = true;
            }
            if let Some(c) = cover.as_ref() {
                if e.cover.as_deref() != Some(c.as_str()) {
                    e.cover = Some(c.clone());
                    changed = true;
                }
            }
            if let Some(mid) = source_model_id.as_ref() {
                if e.source_model_id.as_deref() != Some(mid.as_str()) {
                    e.source_model_id = Some(mid.clone());
                    changed = true;
                }
            }
            // 类型 0=免费不落盘覆盖：其它平台恒 0，写进去会把鲍鱼房间的已知
            // 类型抹掉。只在非零且变化时更新。
            if view.room_type != 0 && e.room_type != view.room_type {
                e.room_type = view.room_type;
                changed = true;
            }
            // 只缓存能还原的合法状态，脏值不写盘（下一轮探测会覆盖内存态）。
            if !status.is_empty()
                && vigilrec_sources::LiveStatus::parse(status).is_some()
                && e.last_live_status != status
            {
                status.clone_into(&mut e.last_live_status);
                changed = true;
            }
            (changed, e.last_live_status.clone())
        };
        if !changed {
            return;
        }
        let Some(repo) = self.store.lock().clone() else {
            return;
        };
        let now = vigilrec_config::clock::wall_ms();
        if let Err(e) = repo.patch_room_meta(
            room_id,
            vigilrec_state::repo::RoomMetaPatch {
                host_name: &view.host_name,
                room_name: &view.room_name,
                cover: cover.as_deref(),
                source_model_id: source_model_id.as_deref(),
                last_live_status: &stored_status,
                room_type: view.room_type,
                at_ms: now,
            },
        ) {
            // 写库失败不回滚内存态：下一次字段变化会再试。
            tracing::warn!(room = %room_id, error = %e, "房间元数据写入 rooms 表失败");
        }
    }
}
