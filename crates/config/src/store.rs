//! 配置快照仓库：`ArcSwap` 无锁读快照 + diff + 热重载。
//!
//! 设计（对齐 04§12.2 / P9 热重载）：
//! - 全局唯一 `ConfigStore`，持有 `ArcSwap<Config>`。读路径 `load_full()` 拿一份
//!   `Arc<Config>` 快照，几乎零成本；写路径 `reload()` 原子替换整份快照。
//! - 热重载语义：**整份替换**（`ArcSwap::store`）。录制中的房间已持有旧 `Arc`，
//!   本轮不受影响，下一轮探测/下一 Session 自然读到新快照——即「旧值直到下一轮」。
//! - `reload_from_file()`：读文件 → 解析 → normalize → validate → store；
//!   任一步失败则**保留旧快照**并把错误返回调用方（不破坏运行态）。
//! - `diff`：给出旧/新快照的结构性差异摘要（只比可公开字段，不含凭据）。

use crate::model::Config;
use crate::{load, ConfigError};
use arc_swap::ArcSwap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 配置仓库（线程安全，可全局共享）。
pub struct ConfigStore {
    inner: ArcSwap<Config>,
    path: PathBuf,
    /// 写路径串行化锁（对齐 girlscam ConfigStore::write_lock）：
    /// `swap`/`save` 是「读旧快照 → 算 diff → 写盘 → 换指针」的多步操作，
    /// 无锁时两个并发写各自基于过期快照，会互相覆盖或写出与内存不一致的文件。
    /// 读路径 `load_full` 不走此锁，保持无锁快照读。
    write_lock: parking_lot::Mutex<()>,
}

/// 热重载错误：加载/校验任一失败。失败时旧快照保持不变。
#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    #[error("配置加载/保存失败: {0}")]
    Config(#[from] ConfigError),
    #[error("配置校验失败: {0}")]
    Validate(#[from] crate::validate::ValidateError),
}

/// 一次重载的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadOutcome {
    /// 结构指纹是否变化（false 表示无实质变化，可跳过下游重建）。
    pub changed: bool,
    /// 变化字段摘要（人类可读，不含凭据明文）。
    pub changes: Vec<String>,
}

impl ConfigStore {
    /// 用给定路径初始化（会尝试从文件加载；不存在则落默认）。默认会做一次校验。
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, ReloadError> {
        let path = path.into();
        let mut cfg = load(&path)?;
        cfg.resolve_tools(path.parent());
        cfg.validate()?;
        Ok(Self {
            inner: ArcSwap::from_pointee(cfg),
            path,
            write_lock: parking_lot::Mutex::new(()),
        })
    }

    /// 用一份现成配置初始化（测试 / app 装配用）。
    pub fn from_config(path: impl Into<PathBuf>, mut cfg: Config) -> Self {
        let path = path.into();
        cfg.resolve_tools(path.parent());
        Self {
            inner: ArcSwap::from_pointee(cfg),
            path,
            write_lock: parking_lot::Mutex::new(()),
        }
    }

    /// 取当前快照（廉价，原子读）。
    pub fn load_full(&self) -> Arc<Config> {
        self.inner.load_full()
    }

    /// 当前配置文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 从文件热重载：解析→normalize→validate→原子替换。
    /// 失败保留旧快照并返回错误。
    pub fn reload_from_file(&self) -> Result<ReloadOutcome, ReloadError> {
        let mut new_cfg = load(&self.path)?;
        new_cfg.resolve_tools(self.path.parent());
        new_cfg.validate()?;
        Ok(self.swap(new_cfg))
    }

    /// 用新配置原子替换（外部已解析校验过时用）。
    pub fn swap(&self, new_cfg: Config) -> ReloadOutcome {
        let _g = self.write_lock.lock();
        let old = self.inner.load_full();
        let changes = diff(&old, &new_cfg);
        let changed = !changes.is_empty();
        self.inner.store(Arc::new(new_cfg));
        ReloadOutcome { changed, changes }
    }

    /// 保存「当前快照」到文件（原子写：tmp + rename）。
    pub fn save(&self) -> Result<(), ReloadError> {
        let _g = self.write_lock.lock();
        let cfg = self.inner.load_full();
        crate::save(&cfg, &self.path)?;
        Ok(())
    }

    /// 先把新快照落盘，成功后再原子替换内存快照。
    ///
    /// 写盘失败时内存快照保持旧值，避免「接口报错但运行态已变、版本号未接受」
    /// 的错位；整个「写盘 + 替换」在同一把写锁内完成。
    pub fn swap_and_save(&self, new_cfg: Config) -> Result<ReloadOutcome, ReloadError> {
        let _g = self.write_lock.lock();
        crate::save(&new_cfg, &self.path)?;
        let old = self.inner.load_full();
        let changes = diff(&old, &new_cfg);
        let changed = !changes.is_empty();
        self.inner.store(Arc::new(new_cfg));
        Ok(ReloadOutcome { changed, changes })
    }
}

/// 比较两份配置的结构性差异，返回可读摘要（不含凭据）。
pub fn diff(a: &Config, b: &Config) -> Vec<String> {
    let mut d = Vec::new();
    macro_rules! cmp {
        ($path:literal, $x:expr, $y:expr) => {
            if $x != $y {
                d.push(format!("{}: {:?} -> {:?}", $path, $x, $y));
            }
        };
    }
    cmp!("rpc.bind", &a.rpc.bind, &b.rpc.bind);
    cmp!(
        "recorder.interval",
        a.recorder.interval,
        b.recorder.interval
    );
    cmp!(
        "recorder.max_concurrent",
        a.recorder.max_concurrent,
        b.recorder.max_concurrent
    );
    cmp!(
        "recorder.max_duration",
        a.recorder.max_duration,
        b.recorder.max_duration
    );
    cmp!(
        "recorder.max_size_mb",
        a.recorder.max_size_mb,
        b.recorder.max_size_mb
    );
    cmp!(
        "recorder.file_template",
        &a.recorder.file_template,
        &b.recorder.file_template
    );
    cmp!(
        "recorder.staging_template",
        &a.recorder.staging_template,
        &b.recorder.staging_template
    );
    cmp!(
        "record.poll_interval_ms",
        a.record.poll_interval_ms,
        b.record.poll_interval_ms
    );
    cmp!(
        "record.empty_round_limit",
        a.record.empty_round_limit,
        b.record.empty_round_limit
    );
    cmp!("output.staging", &a.output.staging, &b.output.staging);
    cmp!("output.archive", &a.output.archive, &b.output.archive);
    cmp!(
        "output.archive_merge_enabled",
        a.output.archive_merge_enabled,
        b.output.archive_merge_enabled
    );
    cmp!(
        "net.browser_profile",
        &a.net.browser_profile,
        &b.net.browser_profile
    );
    cmp!(
        "net.limits.per_host_rps",
        a.net.limits.per_host_rps,
        b.net.limits.per_host_rps
    );
    cmp!(
        "net.limits.per_platform_rps",
        a.net.limits.per_platform_rps,
        b.net.limits.per_platform_rps
    );
    cmp!(
        "monitor.disk_min_free_gb",
        a.monitor.disk_min_free_gb,
        b.monitor.disk_min_free_gb
    );
    // 房间集合差异（按 url 粗比，仅数量变化也报）
    if a.rooms.len() != b.rooms.len() {
        d.push(format!("rooms: {} -> {} 个", a.rooms.len(), b.rooms.len()));
    } else {
        for (i, (ra, rb)) in a.rooms.iter().zip(b.rooms.iter()).enumerate() {
            if ra.url != rb.url || ra.is_enabled() != rb.is_enabled() {
                d.push(format!(
                    "rooms[{i}]: 变更（{}=>enabled {}->{}）",
                    rb.platform,
                    ra.is_enabled(),
                    rb.is_enabled()
                ));
            }
            // 域 Profile 热切换（07§4.2）：只影响下一次探测/落盘，不打断在录，
            // 但仍要出现在 diff 里，便于事件流说明「策略已变」。
            if ra.profile != rb.profile {
                d.push(format!(
                    "rooms[{i}].profile: {:?} -> {:?}",
                    ra.profile, rb.profile
                ));
            }
        }
    }
    // 域 Profile 集合差异（增删改；profile 是策略集合，任何变化都要广播）。
    if a.profiles != b.profiles {
        let mut added: Vec<&String> = b
            .profiles
            .keys()
            .filter(|k| !a.profiles.contains_key(*k))
            .collect();
        let mut removed: Vec<&String> = a
            .profiles
            .keys()
            .filter(|k| !b.profiles.contains_key(*k))
            .collect();
        added.sort();
        removed.sort();
        if !added.is_empty() {
            d.push(format!("profiles: 新增 {:?}", added));
        }
        if !removed.is_empty() {
            d.push(format!("profiles: 删除 {:?}", removed));
        }
        for (k, pb) in &b.profiles {
            if let Some(pa) = a.profiles.get(k) {
                if pa != pb {
                    d.push(format!("profiles.{k}: 策略变更"));
                }
            }
        }
    }
    d
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn store_with_tmp(tag: &str) -> (ConfigStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("vigilrec_store_test_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yml");
        let mut c = Config::default();
        c.normalize();
        crate::save(&c, &p).unwrap();
        (ConfigStore::from_config(&p, c), p)
    }

    #[test]
    fn load_full_returns_snapshot() {
        let (s, _p) = store_with_tmp("snap");
        let snap = s.load_full();
        assert_eq!(snap.recorder.interval, 20);
    }

    #[test]
    fn reload_applies_and_reports_changes() {
        let (s, p) = store_with_tmp("apply");
        // 改文件：max_concurrent 4 -> 9
        let txt = std::fs::read_to_string(&p)
            .unwrap()
            .replace("max_concurrent: 4", "max_concurrent: 9");
        std::fs::write(&p, txt).unwrap();
        let out = s.reload_from_file().unwrap();
        assert!(out.changed);
        assert!(out.changes.iter().any(|c| c.contains("max_concurrent")));
        assert_eq!(s.load_full().recorder.max_concurrent, 9);
    }

    #[test]
    fn reload_invalid_keeps_old_snapshot() {
        let (s, p) = store_with_tmp("invalid");
        // 写入非法 container
        let txt = std::fs::read_to_string(&p)
            .unwrap()
            .replace("container: mp4", "container: mkv");
        std::fs::write(&p, txt).unwrap();
        let err = s.reload_from_file();
        assert!(err.is_err(), "非法配置应拒绝");
        // 旧快照仍可用
        assert_eq!(s.load_full().output.container, "mp4");
    }

    #[test]
    fn resolves_default_tool_names_into_tools_dir() {
        let dir = std::env::temp_dir().join("vigilrec_store_test_tools");
        let _ = std::fs::remove_dir_all(&dir);
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("ffmpeg"), b"x").unwrap();
        std::fs::write(tools.join("ffprobe"), b"x").unwrap();
        let mut c = Config::default();
        c.normalize();
        let store = ConfigStore::from_config(dir.join("config.yml"), c);
        let snap = store.load_full();
        assert_eq!(
            snap.recorder.ffmpeg_path,
            tools.join("ffmpeg").to_string_lossy()
        );
        assert_eq!(
            snap.recorder.ffprobe_path,
            tools.join("ffprobe").to_string_lossy()
        );

        // 显式配置的路径不能被覆盖。
        let mut explicit = Config::default();
        explicit.recorder.ffmpeg_path = "/opt/custom/ffmpeg".into();
        explicit.normalize();
        let store = ConfigStore::from_config(dir.join("config.yml"), explicit);
        assert_eq!(store.load_full().recorder.ffmpeg_path, "/opt/custom/ffmpeg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_detects_room_and_scalar() {
        let mut a = Config::default();
        a.normalize();
        let mut b = a.clone();
        b.recorder.max_concurrent = 8;
        b.rooms.push(crate::model::RoomConfig {
            platform: "douyin".into(),
            url: "u".into(),
            ..Default::default()
        });
        let d = diff(&a, &b);
        assert!(d.iter().any(|x| x.contains("max_concurrent")));
        assert!(d.iter().any(|x| x.contains("rooms")));
    }
}
