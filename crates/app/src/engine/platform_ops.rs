//! `PlatformOps` 的引擎实现：把泛型平台操作转给 `sources::platform_ops`。
//!
//! 本文件不出现平台名：所有平台分发在 L1 层完成，这里只负责构造 `AdapterCtx`
//! 与错误映射。

use super::*;

fn op_error(e: SourceError) -> ApiError {
    ApiError::bad_request("platform.op_failed", format!("平台操作失败：{e}"))
}

#[async_trait]
impl vigilrec_httpd::PlatformOps for Engine {
    async fn platform_candidates(
        &self,
        platform: &str,
        query: vigilrec_sources::add_model::CandidateQuery,
    ) -> Result<vigilrec_sources::add_model::CandidatePage, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::candidates(&ctx, platform, &query)
            .await
            .map_err(op_error)
    }

    async fn platform_options(
        &self,
        platform: &str,
        source: &str,
    ) -> Result<Vec<vigilrec_sources::add_model::SelectorOption>, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::options(&ctx, platform, source)
            .await
            .map_err(op_error)
    }

    async fn platform_account_state(
        &self,
        platform: &str,
    ) -> Result<vigilrec_sources::platform_ops::AccountSnapshot, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_state(&ctx, platform)
            .await
            .map_err(op_error)
    }

    async fn platform_account_login(
        &self,
        platform: &str,
    ) -> Result<vigilrec_sources::platform_ops::LoginOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_login(&ctx, platform)
            .await
            .map_err(op_error)
    }

    async fn platform_account_guest(
        &self,
        platform: &str,
    ) -> Result<vigilrec_sources::platform_ops::LoginOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_guest(&ctx, platform)
            .await
            .map_err(op_error)
    }

    async fn platform_account_new_device(
        &self,
        platform: &str,
    ) -> Result<vigilrec_sources::platform_ops::LoginOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_new_device(&ctx, platform)
            .await
            .map_err(op_error)
    }

    async fn platform_account_sms_code(
        &self,
        platform: &str,
        mobile: &str,
    ) -> Result<vigilrec_sources::platform_ops::LoginOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_sms_code(&ctx, platform, mobile)
            .await
            .map_err(op_error)
    }

    async fn platform_cookie_check(
        &self,
        platform: &str,
    ) -> Result<vigilrec_sources::platform_ops::CookieCheckOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_cookie_check(&ctx, platform)
            .await
            .map_err(op_error)
    }

    async fn platform_account_login_code(
        &self,
        platform: &str,
        mobile: &str,
        code: &str,
    ) -> Result<vigilrec_sources::platform_ops::LoginOutcome, ApiError> {
        let ctx = self.platform_ctx(platform)?;
        vigilrec_sources::platform_ops::account_login_code(&ctx, platform, mobile, code)
            .await
            .map_err(op_error)
    }
}
