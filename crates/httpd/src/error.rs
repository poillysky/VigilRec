//! 统一错误体（`docs/1-架构/04-数据模型与API契约.md` §1 第 6 条）。
//!
//! 契约原文：所有非 2xx 返回 `{ "error": { "code": "...", "message": "...", "detail": {...} } }`。
//!
//! **为什么错误体必须统一**：前端只写一套错误处理。若某些端点返回裸字符串、某些返回
//! `{"msg":...}`，前端每个请求都要猜形状，猜错时把错误体当成功数据渲染——比直接失败更糟。
//!
//! **`code` 与 `message` 分工**：`code` 是稳定机器标识（前端据此分支 + i18n 查表），
//! `message` 是给人看的兜底中文。两者都不能省：只给 `code` 时日志里看不出发生了什么，
//! 只给 `message` 时前端只能匹配字符串（一改文案前端就静默失效）。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use vigilrec_config::ErrCode;

/// 一个可以变成 HTTP 响应的 API 错误。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// HTTP 状态码。
    pub status: StatusCode,
    /// 稳定错误码（如 `fs.outside_roots`）。
    pub code: String,
    /// 给人看的消息。
    pub message: String,
    /// 可选结构化细节。
    pub detail: Option<Value>,
}

impl ApiError {
    /// 通用构造。
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    /// 业务错误 → HTTP 错误：状态码已有统一错误码映射时用它，否则保留细粒度 `code`。
    ///
    /// `ErrCode::from_http_status` 目前覆盖 401/403/418/429，正好覆盖鉴权失效、
    /// 路径越界、限流这三类跨层语义。404/409/400/500 刻意不归类（见其文档），
    /// 这些状态继续用各层自己的码，避免把「分片还没生成」误归成 CDN 故障。
    pub fn from_business_error(
        status: StatusCode,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let code = match ErrCode::from_http_status(status.as_u16()) {
            Some(ec) => ec.as_str().to_string(),
            None => code.into(),
        };
        Self::new(status, code, message)
    }

    /// 附加结构化细节。
    #[must_use]
    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    /// 400。
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    /// 401。
    pub fn unauthorized(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }

    /// 403。
    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    /// 404。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 409。
    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 429。
    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, codes::AUTH_LOCKED, message)
    }

    /// 500。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    /// 503：依赖尚未就绪（如状态库没打开、编排器没启动）。
    pub fn unavailable(what: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            format!("{} 尚未就绪", what.into()),
        )
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "detail": self.detail.unwrap_or(Value::Null),
            }
        });
        (self.status, Json(body)).into_response()
    }
}

impl From<crate::fsguard::FsError> for ApiError {
    fn from(e: crate::fsguard::FsError) -> Self {
        let status = match &e {
            crate::fsguard::FsError::Empty | crate::fsguard::FsError::Nul => {
                StatusCode::BAD_REQUEST
            }
            crate::fsguard::FsError::OutsideRoots { .. } => StatusCode::FORBIDDEN,
            crate::fsguard::FsError::SymlinkEscape { .. } => StatusCode::FORBIDDEN,
            crate::fsguard::FsError::NotFound { .. } => StatusCode::NOT_FOUND,
            crate::fsguard::FsError::NotDir { .. } => StatusCode::BAD_REQUEST,
            crate::fsguard::FsError::Exists { .. } => StatusCode::CONFLICT,
            crate::fsguard::FsError::Io { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::from_business_error(status, e.code(), e.message())
    }
}

impl From<crate::state::UpdateError> for ApiError {
    fn from(e: crate::state::UpdateError) -> Self {
        let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::BAD_REQUEST);
        let mut out = Self::new(status, e.code(), e.to_string());
        if let crate::state::UpdateError::VersionConflict { submitted, current } = &e {
            out = out.with_detail(json!({ "submitted": submitted, "current": current }));
        }
        out
    }
}

impl From<crate::auth::AuthError> for ApiError {
    fn from(e: crate::auth::AuthError) -> Self {
        let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::UNAUTHORIZED);
        let mut out = Self::from_business_error(status, e.code(), e.to_string());
        if let crate::auth::AuthError::Locked { retry_after_secs } = &e {
            out = out.with_detail(json!({ "retry_after_secs": retry_after_secs }));
        }
        out
    }
}

impl From<vigilrec_state::StoreError> for ApiError {
    fn from(e: vigilrec_state::StoreError) -> Self {
        Self::internal(format!("状态库错误：{e}"))
    }
}

/// 处理器统一返回类型。
pub type ApiResult<T> = Result<T, ApiError>;

/// 稳定的 API 错误码契约（前端据此分支 + i18n 查表，见 `docs/1-架构/04-数据模型与API契约.md`）。
///
/// 集中在此避免各 api 文件手写字符串字面量导致拼写漂移、前端静默失配。
/// 新增码请只在此登记，调用点一律引用常量。
pub mod codes {
    // config.*
    pub const CONFIG_BAD_VALUE: &str = "config.bad_value";
    pub const CONFIG_BAD_PATH: &str = "config.bad_path";
    pub const CONFIG_VERSION_CONFLICT: &str = "config.version_conflict";
    pub const CONFIG_NOT_WRITABLE: &str = "config.not_writable";
    pub const CONFIG_MASKED_PAYLOAD: &str = "config.masked_payload";
    // room.*
    pub const ROOM_BAD_URL: &str = "room.bad_url";
    pub const ROOM_BAD_VALUE: &str = "room.bad_value";
    pub const ROOM_BAD_FIELD: &str = "room.bad_field";
    pub const ROOM_UNKNOWN_PLATFORM: &str = "room.unknown_platform";
    // fs.*
    pub const FS_OUTSIDE_ROOTS: &str = "fs.outside_roots";
    pub const FS_PURGE_DIR: &str = "fs.purge_dir";
    /// 单文件删除（无索引记录的孤儿成品）。
    pub const FS_DELETE_FILE: &str = "fs.delete_file";
    pub const FS_PURGE_ARCHIVE: &str = "fs.purge_archive";
    pub const FS_PURGE_DIR_SCOPE: &str = "fs.purge_dir_scope";
    pub const FS_NOT_FOUND: &str = "fs.not_found";
    pub const FS_NOT_DIR: &str = "fs.not_dir";
    pub const FS_EXISTS: &str = "fs.exists";
    pub const FS_INVALID: &str = "fs.invalid";
    pub const FS_INVALID_REL: &str = "fs.invalid_rel";
    pub const FS_EMPTY: &str = "fs.empty";
    pub const FS_IO: &str = "fs.io";
    // auth.*
    pub const AUTH_BAD_TOKEN: &str = "auth.bad_token";
    pub const AUTH_SETUP_REQUIRED: &str = "auth.setup_required";
    pub const AUTH_BAD_PASSWORD: &str = "auth.bad_password";
    pub const AUTH_WEAK_PASSWORD: &str = "auth.weak_password";
    pub const AUTH_MISSING: &str = "auth.missing";
    pub const AUTH_LOCKED: &str = "auth.locked";
    pub const AUTH_IP_MISMATCH: &str = "auth.ip_mismatch";
    // update.*
    pub const UPDATE_VERIFY_FAILED: &str = "update.verify_failed";
    pub const UPDATE_SPAWN_FAILED: &str = "update.spawn_failed";
    pub const UPDATE_REPLACE_DISABLED: &str = "update.replace_disabled";
    pub const UPDATE_IO_FAILED: &str = "update.io_failed";
    pub const UPDATE_DOWNLOAD_FAILED: &str = "update.download_failed";
    pub const UPDATE_NO_MANIFEST: &str = "update.no_manifest";
    pub const UPDATE_NO_ASSET: &str = "update.no_asset";
    pub const UPDATE_MANIFEST: &str = "update.manifest";
    pub const UPDATE_DOWNLOAD: &str = "update.download";
    pub const UPDATE_CONFIRM_REQUIRED: &str = "update.confirm_required";
    pub const UPDATE_CONFIRM_MISMATCH: &str = "update.confirm_mismatch";
    pub const UPDATE_UNSUPPORTED_PLATFORM: &str = "update.unsupported_platform";
    // record.*
    pub const RECORD_SEGMENT_FAIL_LIMIT: &str = "record.segment_fail_limit";
    pub const RECORD_PENDING_LIMIT: &str = "record.pending_limit";
    pub const RECORD_EMPTY_ROUND_LIMIT: &str = "record.empty_round_limit";
    pub const CONFIG_SAVE_FAILED: &str = "config.save_failed";
    // proxy.*
    pub const PROXY_BAD_LEG: &str = "proxy.bad_leg";
    pub const PROXY_AUTH_INCOMPLETE: &str = "proxy.auth_incomplete";
    pub const PROXY_BAD_TARGET: &str = "proxy.bad_target";
    pub const PROXY_RELOAD_FAILED: &str = "proxy.reload_failed";
    // auth.*（补）
    pub const AUTH_ALREADY_SETUP: &str = "auth.already_setup";
    // fs.*（补）
    pub const FS_MISSING_REL: &str = "fs.missing_rel";
    pub const FS_CLEANUP: &str = "fs.cleanup";
    pub const FS_CLEANUP_ROOT: &str = "fs.cleanup_root";
    // alert.*
    pub const ALERT_BAD_CONFIG: &str = "alert.bad_config";
    pub const ALERT_UNKNOWN_CHANNEL: &str = "alert.unknown_channel";
    pub const ALERT_TEST_TIMEOUT: &str = "alert.test_timeout";
    // cover.*
    pub const COVER_BAD_URL: &str = "cover.bad_url";
    // bigo.* / stripchat.* / nsfw.* / secret.*
    pub const BIGO_BAD_TAB: &str = "bigo.bad_tab";
    pub const STRIPCHAT_BAD_TAB: &str = "stripchat.bad_tab";
    pub const STRIPCHAT_BAD_TAG: &str = "stripchat.bad_tag";
    pub const STRIPCHAT_USER_NOT_FOUND: &str = "stripchat.user_not_found";
    pub const NSFW_NO_ROOM_LIST: &str = "nsfw.no_room_list";
    pub const SECRET_NOT_READABLE: &str = "secret.not_readable";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_body_matches_contract_shape() {
        let e = ApiError::forbidden("fs.outside_roots", "路径不在允许范围内")
            .with_detail(json!({ "requested": "/etc" }));
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(e.code, "fs.outside_roots");
        assert_eq!(e.message, "路径不在允许范围内");
        assert!(e.detail.is_some());
    }

    #[test]
    fn fs_errors_map_to_expected_statuses() {
        let cases: Vec<(crate::fsguard::FsError, u16)> = vec![
            (
                crate::fsguard::FsError::Empty,
                StatusCode::BAD_REQUEST.as_u16(),
            ),
            (
                crate::fsguard::FsError::OutsideRoots {
                    requested: "/etc".into(),
                },
                StatusCode::FORBIDDEN.as_u16(),
            ),
            (
                crate::fsguard::FsError::NotFound { path: "/x".into() },
                StatusCode::NOT_FOUND.as_u16(),
            ),
            (
                crate::fsguard::FsError::Exists { path: "/x".into() },
                StatusCode::CONFLICT.as_u16(),
            ),
        ];
        for (fs, want) in cases {
            let api: ApiError = fs.into();
            assert_eq!(api.status.as_u16(), want, "{api}");
        }
    }

    #[test]
    fn auth_locked_maps_to_429_and_carries_retry_after() {
        let api: ApiError = crate::auth::AuthError::Locked {
            retry_after_secs: 42,
        }
        .into();
        assert_eq!(api.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            api.detail
                .as_ref()
                .and_then(|d| d["retry_after_secs"].as_u64()),
            Some(42)
        );
    }

    #[test]
    fn auth_errors_use_unified_errcode_when_status_is_mapped() {
        // 401/429 在 ErrCode 表里有统一码：HTTP 响应必须带它，前端只认一套。
        let bad_token: ApiError = crate::auth::AuthError::BadToken.into();
        assert_eq!(bad_token.status, StatusCode::UNAUTHORIZED);
        assert_eq!(bad_token.code, ErrCode::AuthExpired.as_str());

        let locked: ApiError = crate::auth::AuthError::Locked {
            retry_after_secs: 9,
        }
        .into();
        assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(locked.code, ErrCode::NetRateLimit.as_str());
        assert_eq!(
            locked.detail.expect("限流错误必须带 detail")["retry_after_secs"],
            9,
            "统一错误码不能吞掉限流细节"
        );

        // 409/400 没有 ErrCode 映射：保留细粒度码，不能被误归成鉴权失效。
        let setup: ApiError = crate::auth::AuthError::SetupRequired.into();
        assert_eq!(setup.code, "auth.setup_required");
        let weak: ApiError = crate::auth::AuthError::WeakPassword {
            reason: "太短".into(),
        }
        .into();
        assert_eq!(weak.code, "auth.weak_password");
    }

    #[test]
    fn fs_errors_use_unified_errcode_when_status_is_mapped() {
        // 403 → NET_FORBIDDEN：路径越界与符号链接逃逸都落同一个稳定码。
        for fs in [
            crate::fsguard::FsError::OutsideRoots {
                requested: "/etc".into(),
            },
            crate::fsguard::FsError::SymlinkEscape {
                resolved: "/etc/passwd".into(),
            },
        ] {
            let api: ApiError = fs.into();
            assert_eq!(api.status, StatusCode::FORBIDDEN);
            assert_eq!(api.code, ErrCode::NetForbidden.as_str());
        }

        // 404/409/400/500 未映射，继续用 fs.* 码，供前端区分「没生成」与「已存在」。
        let missing: ApiError = crate::fsguard::FsError::NotFound { path: "/x".into() }.into();
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        assert_eq!(missing.code, "fs.not_found");
        let exists: ApiError = crate::fsguard::FsError::Exists { path: "/x".into() }.into();
        assert_eq!(exists.code, "fs.exists");
    }

    #[test]
    fn update_conflict_carries_both_versions() {
        let api: ApiError = crate::state::UpdateError::VersionConflict {
            submitted: 3,
            current: 7,
        }
        .into();
        assert_eq!(api.status, StatusCode::CONFLICT);
        let d = api.detail.expect("detail");
        assert_eq!(d["submitted"], 3);
        assert_eq!(d["current"], 7);
    }

    #[test]
    fn unavailable_message_names_the_component() {
        let e = ApiError::unavailable("状态库");
        assert_eq!(e.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(e.message.contains("状态库"));
    }
}
