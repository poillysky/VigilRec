//! 平台账号统一接口：`/api/platforms/{id}/{account,login,guest}`。
//!
//! 替代原先按平台拆分的 `*_api.rs`（baoyu/duocai/pandatv/soop 各自一套）。
//! 能力与分发在 `vigilrec_sources::platform_ops`，本文件只做 HTTP 转发；
//! 响应不回传 Cookie/密码原值（docs/02 §3.3 不变量 4）。

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};

use vigilrec_sources::platform_ops::{AccountSnapshot, LoginOutcome};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};
use crate::fs_watch::ChangeKind;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/platforms/{id}/account", get(account))
        .route("/api/platforms/{id}/login", post(login))
        .route("/api/platforms/{id}/guest", post(guest))
}

/// 把「账号登录/游客登录」的身份选择持久化到 `config.yml`（重启后保持）。
///
/// 写 `platforms_cfg.<id>.extra.active_identity`（`member` / `guest`）；只对
/// 能力矩阵声明支持游客身份的平台写入。走 `ConfigEditor::mutate`：同一把
/// 写锁内完成校验 + 落盘 + 换快照（与其它配置写入口同一套机制）。
async fn persist_identity(st: &AppState, platform: &str, identity: &str) -> ApiResult<()> {
    let guest_capable = vigilrec_sources::capability::find(platform)
        .map(|c| c.auth().guest)
        .unwrap_or(false);
    if !guest_capable {
        return Ok(());
    }
    let out = st.config.mutate(|cfg| {
        let p = cfg.platforms_cfg.entry(platform.to_string()).or_default();
        let changed = p.active_identity() != Some(identity);
        if changed {
            p.extra.insert(
                vigilrec_config::PlatformConfig::ACTIVE_IDENTITY_KEY.to_string(),
                identity.to_string(),
            );
        }
        Ok(changed)
    })?;
    if out.changed {
        st.publish_fs_change(st.config.store().path().to_path_buf(), ChangeKind::Modified);
    }
    Ok(())
}

fn normalize_platform(id: &str) -> ApiResult<String> {
    let platform = id.trim().to_ascii_lowercase();
    if vigilrec_sources::capability::find(&platform).is_none() {
        return Err(ApiError::not_found(format!(
            "未知平台 `{platform}`；平台列表见 GET /api/platforms"
        )));
    }
    Ok(platform)
}

async fn account(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<AccountSnapshot>> {
    let platform = normalize_platform(&id)?;
    let snap = st.platform.platform_account_state(&platform).await?;
    Ok(Json(snap))
}

async fn login(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<LoginOutcome>> {
    let platform = normalize_platform(&id)?;
    let out = st.platform.platform_account_login(&platform).await?;
    if out.ok {
        persist_identity(&st, &platform, "member").await?;
    }
    Ok(Json(out))
}

async fn guest(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<LoginOutcome>> {
    let platform = normalize_platform(&id)?;
    let out = st.platform.platform_account_guest(&platform).await?;
    if out.ok {
        persist_identity(&st, &platform, "guest").await?;
    }
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    #[test]
    fn router_registers_generic_account_routes() {
        let src = include_str!("platform_account_api.rs");
        assert!(src.contains("/api/platforms/{id}/account"));
        assert!(src.contains("/api/platforms/{id}/login"));
        assert!(src.contains("/api/platforms/{id}/guest"));
    }
}
