//! 平台接口的唯一注册点（跨平台泛型路由）。
//!
//! 平台专属 `*_api.rs` 已全部收口为三条泛型入口：
//! - 统一添加模型（`add_api`）：`add-model / add-options / candidates`
//! - 账号统一接口（`platform_account_api`）：`account / login / guest`
//!
//! 装配层（`app/router.rs`）不直接 merge 这些模块，只经 [`routers`] 统一折叠。

use std::sync::Arc;

use axum::Router;

use crate::AppState;

/// 全部平台路由（泛型）。
pub fn routers() -> Vec<Router<Arc<AppState>>> {
    vec![
        crate::add_api::router(),
        crate::platform_account_api::router(),
    ]
}

#[cfg(test)]
mod tests {
    /// 装配层不得绕过本模块直连平台路由，否则「加平台只改一处」立刻失效。
    #[test]
    fn app_never_merges_platform_routers_directly() {
        let src = include_str!("app/router.rs");
        for name in ["add_api", "platform_account_api"] {
            let needle = format!("{name}::router()");
            assert!(
                !src.contains(&needle),
                "app/router.rs 不得直连 {needle}，必须走 platform_api::routers()"
            );
        }
        assert!(
            src.contains("platform_api::routers()"),
            "app/router.rs 必须通过 platform_api::routers() 装配平台接口"
        );
    }

    /// 控制面接缝不得再长回平台专属方法（「一个平台一套方法」的回归守卫）。
    #[test]
    fn room_control_has_no_platform_specific_methods() {
        let src = include_str!("app/control.rs");
        for name in [
            "baoyu",
            "duocai",
            "bigo",
            "stripchat",
            "fc2",
            "nsfw",
            "pandatv",
            "soop",
        ] {
            for needle in [format!("fn {name}_"), format!("fn {name}(")] {
                assert!(
                    !src.contains(&needle),
                    "RoomControl/PlatformOps 接缝不得出现平台专属方法：{needle}"
                );
            }
        }
    }

    /// 控制面 handler 不认平台名：平台分发全部在 sources::platform_ops。
    #[test]
    fn generic_platform_handlers_have_no_platform_names() {
        for (path, full_src) in [
            ("add_api.rs", include_str!("add_api.rs")),
            (
                "platform_account_api.rs",
                include_str!("platform_account_api.rs"),
            ),
            (
                "app/engine/platform_ops.rs",
                include_str!("../../app/src/engine/platform_ops.rs"),
            ),
            (
                "app/engine/control.rs",
                include_str!("../../app/src/engine/control.rs"),
            ),
            ("rooms_api.rs", include_str!("rooms_api.rs")),
            ("cover_cache.rs", include_str!("cover_cache.rs")),
        ] {
            // 只看生产代码（测试里用平台名做样例是允许的）。
            let src = full_src.split("#[cfg(test)]").next().unwrap_or(full_src);
            for name in [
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
            ] {
                let needle = format!("\"{name}\"");
                assert!(!src.contains(&needle), "{path} 出现平台硬编码：{needle}");
            }
        }
    }

    /// 阶段 Hook 只经 `sources::behavior` 声明拿平台特例，不直接认平台名。
    #[test]
    fn stage_hooks_have_no_platform_names() {
        let src = include_str!("../../app/src/engine/hooks.rs");
        for name in [
            "douyin",
            "baoyu",
            "duocai",
            "stripchat",
            "chaturbate",
            "pandatv",
            "soop",
            "bigo",
            "fc2",
        ] {
            assert!(
                !src.contains(name),
                "engine/hooks.rs 不得出现平台名（应走 sources::behavior）：{name}"
            );
        }
    }
}
