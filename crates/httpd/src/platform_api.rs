//! 平台专属 HTTP 接口的唯一注册点（B5）。
//!
//! 平台接口（房间列表、登录、子平台枚举）原来在 `app.rs` 里逐个 `.merge()`
//! 写死，加一个平台就要改装配层——这正是基座不该认识平台名的反面。这里把
//! 「有哪些平台接口模块」收敛成一张表，`app.rs` 只循环 merge 一次。
//!
//! 新增平台时：写 `crates/httpd/src/<platform>_api.rs`，在 [`routers`] 里加一行，
//! `app.rs` 不动。

use std::sync::Arc;

use axum::Router;

use crate::AppState;

/// 全部平台专属路由。
///
/// 顺序无关（路径互不重叠）；`platform_health_api` 是**跨平台**的自检端点
/// （`/api/platforms/{id}/health`），不属于某个平台，故不在此列。
pub fn routers() -> Vec<Router<Arc<AppState>>> {
    vec![
        crate::baoyu_api::router(),
        crate::duocai_api::router(),
        crate::bigo_api::router(),
        crate::stripchat_api::router(),
        crate::fc2_api::router(),
        crate::nsfw_api::router(),
        crate::pandatv_api::router(),
        crate::soop_api::router(),
    ]
}

#[cfg(test)]
mod tests {
    /// 装配层不得绕过本模块直连平台路由，否则「加平台只改一处」立刻失效。
    #[test]
    fn app_never_merges_platform_routers_directly() {
        // 装配代码在 `app/router.rs`（审计 C-01 把 `app.rs` 拆成目录后路径变了）。
        let src = include_str!("app/router.rs");
        for name in [
            "baoyu_api",
            "bigo_api",
            "stripchat_api",
            "fc2_api",
            "nsfw_api",
        ] {
            let needle = format!("{name}::router()");
            assert!(
                !src.contains(&needle),
                "app.rs 不得直连 {needle}，必须走 platform_api::routers()"
            );
        }
        assert!(
            src.contains("platform_api::routers()"),
            "app.rs 必须通过 platform_api::routers() 装配平台接口"
        );
    }
}
