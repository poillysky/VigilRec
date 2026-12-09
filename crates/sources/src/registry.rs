//! 适配器注册与选择（对齐 06-L1适配器扩展规范 §5）。
//!
//! 规则：**按 room.platform 精确匹配**，不做 URI 猜测；未知平台直接报错，不静默落 generic；
//! generic 只接受显式 platform: generic 的直链房间。

use std::sync::Arc;

use crate::adapter::SourceAdapter;

/// 适配器注册表。顺序即「专有优先，generic 最后」。
pub struct AdapterRegistry {
    adapters: Vec<Arc<dyn SourceAdapter>>,
}

impl AdapterRegistry {
    /// 用给定顺序构造（顺序即匹配优先级）。
    pub fn new(adapters: Vec<Arc<dyn SourceAdapter>>) -> Self {
        Self { adapters }
    }

    /// 内置注册表：douyin / baoyu / duocai / stripchat / chaturbate / cam4 /
    /// camsoda / amateurtv / pandatv / bigo / fc2 / agora / generic（generic 最后）。
    pub fn builtin() -> Self {
        Self::new(vec![
            Arc::new(crate::adapters::douyin::Douyin),
            Arc::new(crate::adapters::baoyu::Baoyu),
            Arc::new(crate::adapters::duocai::DuoCai),
            Arc::new(crate::adapters::stripchat::Stripchat),
            Arc::new(crate::adapters::chaturbate::Chaturbate),
            Arc::new(crate::adapters::cam4::Cam4),
            Arc::new(crate::adapters::camsoda::CamSoda),
            Arc::new(crate::adapters::amateurtv::AmateurTv),
            Arc::new(crate::adapters::pandatv::PandaTv),
            Arc::new(crate::adapters::bigo::Bigo),
            Arc::new(crate::adapters::fc2::Fc2),
            Arc::new(crate::adapters::agora::Agora),
            Arc::new(crate::adapters::generic::Generic),
        ])
    }

    /// 按平台名精确取适配器。
    pub fn for_platform(&self, platform: &str) -> Option<Arc<dyn SourceAdapter>> {
        self.adapters.iter().find(|a| a.name() == platform).cloned()
    }

    /// 按 URL 猜平台（仅用于「platform 留空时自动识别」，非选择主路径）。
    pub fn detect(&self, url: &str) -> Option<Arc<dyn SourceAdapter>> {
        self.adapters.iter().find(|a| a.matches(url)).cloned()
    }

    /// 已注册平台名（展示用）；generic 排最后。
    pub fn names(&self) -> Vec<&'static str> {
        self.adapters.iter().map(|a| a.name()).collect()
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
        assert_eq!(names.len(), 13);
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
}
