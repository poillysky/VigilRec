use crate::adapter::AdapterCtx;
use crate::error::SourceError;

/// 添加房间前的平台预校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrecheckOutcome {
    /// 平台无预校验能力：照原流程添加。
    Skipped,
    /// 平台确认目标存在并给出内部 ID。
    Confirmed(String),
    /// 平台精确回答目标不存在。
    Missing,
}

/// 平台预校验（当前只有 Stripchat 具备一次请求换内部 ID 的能力）。
pub async fn precheck_room(
    ctx: &AdapterCtx,
    platform: &str,
    url: &str,
) -> Result<PrecheckOutcome, SourceError> {
    if platform != "stripchat" {
        return Ok(PrecheckOutcome::Skipped);
    }
    match crate::adapters::stripchat::lookup_user_id(ctx, url).await {
        Ok(Some(id)) => Ok(PrecheckOutcome::Confirmed(id.to_string())),
        Ok(None) => Ok(PrecheckOutcome::Missing),
        Err(e) => {
            tracing::warn!(platform, url, error = %e, "stripchat 用户名校验失败，放行添加");
            Ok(PrecheckOutcome::Skipped)
        }
    }
}
