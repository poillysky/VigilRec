//! 配置编辑器：全局写锁 + 乐观锁版本 + 落盘。
//!
//! 所有配置写入（单字段、结构性改动、整份替换、磁盘热重载）都从这里进，
//! 保证「读-改-校验-落盘」在**同一把锁**内完成。

use std::sync::Arc;

use vigilrec_config::store::ConfigStore;
use vigilrec_config::Config;

use crate::events::VersionGuard;

use super::{apply_update, FieldPath, FieldUpdate, UpdateError};

/// 配置编辑器：全局写锁 + 乐观锁版本 + 落盘。
///
/// 锁的粒度是**整次「读-改-校验-落盘」**而不是只锁内存改值：两次并发 PUT 若只
/// 锁改值，A 落盘时读到的可能是 B 改后的内存（`save` 内部又读一次快照），于是
/// 两次落盘写出同一个版本、丢掉一次修改。`16§12.3` 要求的
/// `CONFIG_FILE_LOCK` 就是这个语义。
pub struct ConfigEditor {
    store: Arc<ConfigStore>,
    lock: parking_lot::Mutex<()>,
    version: parking_lot::Mutex<VersionGuard>,
}

impl std::fmt::Debug for ConfigEditor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印配置内容：`Config` 含凭据明文（红线 5），`{:?}` 一旦落到日志
        // 就等于把 token 写进日志文件。只暴露路径与版本号。
        f.debug_struct("ConfigEditor")
            .field("path", &self.store.path())
            .field("version", &self.version())
            .finish()
    }
}

impl ConfigEditor {
    /// 用配置仓库构造。
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self {
            store,
            lock: parking_lot::Mutex::new(()),
            version: parking_lot::Mutex::new(VersionGuard::new()),
        }
    }

    /// 当前版本。
    pub fn version(&self) -> u64 {
        self.version.lock().current()
    }

    /// 已分配到的最高版本（含尚未落盘的）。
    pub fn allocated(&self) -> u64 {
        self.version.lock().allocated()
    }

    /// 配置仓库。
    pub fn store(&self) -> &Arc<ConfigStore> {
        &self.store
    }

    /// 应用一次单字段更新：校验 → 改内存 → `validate` → 落盘 → 换快照。
    ///
    /// 顺序不能换：**先 `validate` 再落盘**，否则非法配置（如 `container=ts`）
    /// 会先写进文件、再被拒，下次启动直接起不来；而 `validate` 不过时内存里的
    /// `Config` 已被改过，所以这里在克隆上改、校验通过才提交。
    pub fn update(&self, req: &FieldUpdate) -> Result<UpdateOutcome, UpdateError> {
        let path = FieldPath::parse(&req.field)?;
        let _guard = self.lock.lock();

        let current = self.store.load_full();
        let now_version = self.version.lock().current();
        if let Some(submitted) = req.version {
            if submitted != now_version {
                return Err(UpdateError::VersionConflict {
                    submitted,
                    current: now_version,
                });
            }
        }

        let mut next = (*current).clone();
        let changed = apply_update(&mut next, &path, &req.value)?;
        if !changed {
            // 值没变：不取号、不落盘、不广播。取号会让其它客户端的乐观锁无端失败。
            return Ok(UpdateOutcome {
                changed: false,
                version: now_version,
                field: path.render(),
            });
        }

        // 归一化 + 校验（与热重载同一套规则，避免「接口能写进配置加载会拒的值」）
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: path.render(),
            msg: e.to_string(),
        })?;

        let new_version = self.version.lock().bump();
        self.store
            .swap_and_save(next)
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        // Kiwi 网关参数（鲍鱼/多彩共用的全局配置）随配置快照一起热更新。
        vigilrec_sources::kiwi::sync_from_config(&self.store.load_full());
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: path.render(),
        })
    }

    /// 在全局锁内对整份配置做一次结构性改动（房间增删、批量改）。
    ///
    /// **为什么不复用 `update`**：`update` 只认白名单字段路径，而「新增一个房间」
    /// 是往 `Vec` 里推元素、没有稳定的字段路径可写（`rooms[3]` 在并发删除下会指到
    /// 别的房间）。房间增删必须有「读-改-写」在同一把锁里完成。
    ///
    /// 顺序与 `update` 一致：克隆上改 → `normalize` → `validate` → 取号 → 落盘。
    /// `f` 返回 `false` 表示没改动，此时**不取号也不落盘**。
    pub fn mutate<F>(&self, f: F) -> Result<UpdateOutcome, UpdateError>
    where
        F: FnOnce(&mut Config) -> Result<bool, UpdateError>,
    {
        let _guard = self.lock.lock();
        let current = self.store.load_full();
        let now_version = self.version.lock().current();
        let mut next = (*current).clone();
        if !f(&mut next)? {
            return Ok(UpdateOutcome {
                changed: false,
                version: now_version,
                field: "*".into(),
            });
        }
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        let new_version = self.version.lock().bump();
        self.store
            .swap_and_save(next)
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        // Kiwi 网关参数（鲍鱼/多彩共用的全局配置）随配置快照一起热更新。
        vigilrec_sources::kiwi::sync_from_config(&self.store.load_full());
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }

    /// 从磁盘重读配置并替换（文件监听热重载用，`04§12.2`）。
    ///
    /// 与 [`Self::replace`] 的两点差别，都是为了让「手改文件」这条路自洽：
    ///
    /// 1. **不落盘**。文件里已经是这份内容，再 `save()` 一遍只会刷新 mtime，
    ///    watcher 随即再收到一次事件。虽然下一轮会因为「快照已相等」直接返回，
    ///    但每改一次配置都多绕一圈，日志里全是重复的热重载记录。
    /// 2. **解析/校验失败时保留旧快照**并返回错误。手改文件没有前端校验兜着，
    ///    写错一个缩进的概率远高于走接口；这种时候必须让服务继续用旧配置跑，
    ///    而不是把运行态改坏。
    ///
    /// 相等时返回 `changed: false` 且**不取号**——这是打断「保存→监听→再保存」
    /// 自触发环的关键：程序自己 `save()` 触发的那次回调，读回来必然与快照相等。
    pub fn replace_from_disk(&self) -> Result<UpdateOutcome, UpdateError> {
        let _guard = self.lock.lock();
        let mut next =
            vigilrec_config::load(self.store.path()).map_err(|e| UpdateError::BadValue {
                field: "*".into(),
                msg: format!("读取配置文件失败：{e}"),
            })?;
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        // 比较用**规范化后的当前快照**：`ConfigStore` 的初值可能来自
        // `ConfigStore::from_config(path, cfg)`（调用方手搭的 `Config`，未必
        // 走过 `normalize`）。拿未规范化的副本直接比会误判「有变更」，于是
        // 每次回声都多推一个版本号、多跑一轮代理重建。
        let mut current = (*self.store.load_full()).clone();
        current.normalize();
        let changed = current != next;
        if !changed {
            return Ok(UpdateOutcome {
                changed: false,
                version: self.version.lock().current(),
                field: "*".into(),
            });
        }
        let new_version = self.version.lock().bump();
        // Kiwi 网关参数（鲍鱼/多彩共用的全局配置）随配置快照一起热更新。
        vigilrec_sources::kiwi::sync_from_config(&next);
        self.store.swap(next);
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }

    /// 用整份新配置替换（`PUT /api/config` 与 `PUT /api/raw-config` 用）。
    pub fn replace(&self, cfg: Config) -> Result<UpdateOutcome, UpdateError> {
        let _guard = self.lock.lock();
        let mut next = cfg;
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        // 比较用**规范化后的当前快照**：`ConfigStore` 的初值可能来自
        // `ConfigStore::from_config(path, cfg)`（调用方手搭的 `Config`，未必
        // 走过 `normalize`）。拿未规范化的副本直接比会误判「有变更」，于是
        // 每次回声都多推一个版本号、多跑一轮代理重建。
        let mut current = (*self.store.load_full()).clone();
        current.normalize();
        let changed = current != next;
        if !changed {
            return Ok(UpdateOutcome {
                changed: false,
                version: self.version.lock().current(),
                field: "*".into(),
            });
        }
        let new_version = self.version.lock().bump();
        self.store
            .swap_and_save(next)
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        // Kiwi 网关参数（鲍鱼/多彩共用的全局配置）随配置快照一起热更新。
        vigilrec_sources::kiwi::sync_from_config(&self.store.load_full());
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }
}

/// 一次更新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// 是否真的改动（false = 值相同，未落盘未广播）。
    pub changed: bool,
    /// 更新后的版本号。
    pub version: u64,
    /// 实际改动的字段路径。
    pub field: String,
}
