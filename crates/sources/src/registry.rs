//! 适配器注册与选择（对齐 06-L1适配器扩展规范 §5）。
//!
//! 规则：**按 room.platform 精确匹配**，不做 URI 猜测；未知平台直接报错，不静默落 generic；
//! generic 只接受显式 platform: generic 的直链房间。
//!
//! 2026-12-18：注册表支持**运行时热替换**（`replace_all`）。平台插件更新后由
//! `plugin::PluginManager` 重扫 manifest/wasm 并调用它，新的适配器/版本不需要重启。

use std::sync::{Arc, RwLock};

use crate::adapter::SourceAdapter;

/// 适配器注册表。顺序即「专有优先，generic 最后」。
pub struct AdapterRegistry {
    adapters: RwLock<Vec<Arc<dyn SourceAdapter>>>,
}

impl AdapterRegistry {
    /// 用给定顺序构造（顺序即匹配优先级）。
    pub fn new(adapters: Vec<Arc<dyn SourceAdapter>>) -> Self {
        Self {
            adapters: RwLock::new(adapters),
        }
    }

    /// 内置适配器（不含侧载/插件），顺序即「专有优先，generic 最后」。
    pub(crate) fn builtin_adapters() -> Vec<Arc<dyn SourceAdapter>> {
        vec![
            Arc::new(crate::adapters::douyin::Douyin),
            Arc::new(crate::adapters::baoyu::Baoyu),
            Arc::new(crate::adapters::duocai::DuoCai),
            Arc::new(crate::adapters::stripchat::Stripchat::default()),
            Arc::new(crate::adapters::chaturbate::Chaturbate),
            Arc::new(crate::adapters::cam4::Cam4),
            Arc::new(crate::adapters::camsoda::CamSoda),
            Arc::new(crate::adapters::amateurtv::AmateurTv),
            Arc::new(crate::adapters::pandatv::PandaTv),
            Arc::new(crate::adapters::soop::Soop),
            Arc::new(crate::adapters::bigo::Bigo),
            Arc::new(crate::adapters::fc2::Fc2),
            Arc::new(crate::adapters::agora::Agora),
            Arc::new(crate::adapters::generic::Generic),
        ]
    }

    /// 内置注册表：douyin / baoyu / duocai / stripchat / chaturbate / cam4 /
    /// camsoda / amateurtv / pandatv / soop / bigo / fc2 / agora / generic（generic 最后）。
    pub fn builtin() -> Self {
        Self::new(Self::builtin_adapters())
    }

    /// 内置 + 声明式侧载：侧载插在 generic 之前（专有优先，generic 最后）。
    ///
    /// 侧载失败不改变内置注册表：`sidecar::load` 只返回能用的部分，
    /// 目录缺失/清单损坏都在那里被吞成 `warn`。
    pub fn builtin_with_sidecars(dir: &std::path::Path) -> Self {
        let mut adapters = Self::builtin_adapters();
        let reserved = Self::builtin_names();
        let extra = crate::sidecar::load(dir, &reserved);
        if !extra.is_empty() {
            let at = adapters.len().saturating_sub(1);
            adapters.splice(at..at, extra);
        }
        Self::new(adapters)
    }

    /// 原子替换整个适配器列表（插件热更新后调用）。
    pub fn replace_all(&self, adapters: Vec<Arc<dyn SourceAdapter>>) {
        let mut g = self
            .adapters
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g = adapters;
    }

    /// 当前适配器快照（用于插件管理器重建列表，避免再建一份内置实例）。
    pub fn snapshot_adapters(&self) -> Vec<Arc<dyn SourceAdapter>> {
        self.adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 内置平台名（侧载查重用）。
    ///
    /// 从 [`Self::builtin`] 现取而不是再抄一份清单：两份清单一旦漂移，
    /// 侧载就可能覆盖某个新增内置平台，而这正是侧载最危险的失败方式。
    pub fn builtin_names() -> Vec<&'static str> {
        Self::builtin().names()
    }

    /// 按平台名精确取适配器。
    pub fn for_platform(&self, platform: &str) -> Option<Arc<dyn SourceAdapter>> {
        self.adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|a| a.name() == platform)
            .cloned()
    }

    /// 按 URL 猜平台（仅用于「platform 留空时自动识别」，非选择主路径）。
    pub fn detect(&self, url: &str) -> Option<Arc<dyn SourceAdapter>> {
        self.adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|a| a.matches(url))
            .cloned()
    }

    /// 已注册平台名（展示用）；generic 排最后。
    pub fn names(&self) -> Vec<&'static str> {
        self.adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|a| a.name())
            .collect()
    }

    /// 能力矩阵数据源（GET /api/platforms，前端不硬编码）。
    pub fn capability_matrix(&self) -> Vec<crate::capability::PlatformCapability> {
        crate::capability::builtin_matrix()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn builtin_generic_is_last() {
        let reg = AdapterRegistry::builtin();
        let names = reg.names();
        assert_eq!(*names.last().unwrap(), "generic");
        assert_eq!(names.len(), 14);
        assert_eq!(
            names,
            vec![
                "douyin",
                "baoyu",
                "duocai",
                "stripchat",
                "chaturbate",
                "cam4",
                "camsoda",
                "amateurtv",
                "pandatv",
                "soop",
                "bigo",
                "fc2",
                "agora",
                "generic"
            ]
        );
    }

    #[test]
    fn lookup_by_platform_exact() {
        let reg = AdapterRegistry::builtin();
        assert_eq!(reg.for_platform("douyin").unwrap().name(), "douyin");
        assert!(reg.for_platform("nonexistent").is_none());
    }

    #[test]
    fn detect_matches_url() {
        let reg = AdapterRegistry::builtin();
        assert_eq!(
            reg.detect("https://stripchat.com/foo").unwrap().name(),
            "stripchat"
        );
        assert_eq!(
            reg.detect("https://www.bigo.tv/123").unwrap().name(),
            "bigo"
        );
        assert!(reg.detect("https://unknown.example/x").is_none());
    }

    #[test]
    fn replace_all_hot_swaps_lookup() {
        let reg = AdapterRegistry::builtin();
        assert!(reg.for_platform("douyin").is_some());
        reg.replace_all(vec![]);
        assert!(reg.for_platform("douyin").is_none());
        assert_eq!(reg.names().len(), 0);
    }
}
