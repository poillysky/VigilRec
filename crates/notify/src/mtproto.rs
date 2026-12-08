//! Telegram 大文件分支（`18§6.3` / N-7）的**决策层**。
//!
//! ## 为什么这里只有决策层
//!
//! Bot API 单文件上限 2 GiB。超过就必须走 MTProto 客户端协议——而 MTProto
//! 的第一步是**交互式登录**（手机号 → 短信/设备码 → 可能的二级密码），
//! 一个常驻守护进程没法做这件事。标准解法是拆成两步：
//!
//! 1. 用户在交互式终端跑一次 `vigilrecd telegram-login`，把授权后的会话
//!    存成 `data/telegram.session`；
//! 2. 守护进程只**读**这个会话文件，不再触碰登录流程。
//!
//! 本模块负责第 2 步之前的全部判断：**要不要走 MTProto、会话文件够不够用、
//! 上传该切成几块、失败该归哪一类**。协议本身在 `vigilrec-mtproto` 里自实现
//! （不引 `grammers`：那是一个完整客户端框架，拖二十多个传递依赖，为了
//! 「>2GB 换条上传通道」引入不成比例）；上传编排见
//! [`crate::mtproto_upload`]。
//!
//! ## 为什么还要一个「内联上限」
//!
//! Bot API 的 `sendDocument` 走 `multipart/form-data`，而
//! `vigilrec_net::HttpClient::post` 的 body 是 `Vec<u8>`——**整个文件必须先
//! 读进内存**。协议上 Bot API 允许 2 GiB，但真按 2 GiB 走内联，进程 RSS
//! 会瞬间涨 2 GiB 再加一份编码副本。所以实际路由用
//! [`decide_with_inline_limit`]：超过内联预算就直接走 MTProto（它是
//! 512 KiB 分片流式的，峰值内存与文件大小无关）。
//!
//! ## 为什么不在运行时「尽力试一下」
//!
//! 超过 2 GiB 的成品如果先试 Bot API，会白传 2 GiB 才被拒（按 10 MB/s 算
//! 三分半钟），而且 Telegram 对超限请求返回的是 `400 Bad Request: file is
//! too big`，与「文件损坏」的错误码相同——事后无法区分是超限还是坏文件。
//! 所以在**发送前**按字节数判，超限就走另一条路或明确跳过。

use std::path::{Path, PathBuf};

/// Bot API 单文件上限（2 GiB）。
pub const BOT_API_LIMIT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// MTProto 单文件上限（4 GiB）。
pub const MTPROTO_LIMIT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// MTProto 分块大小（512 KiB，官方推荐的 `part_size` 下限的整数倍）。
pub const MTPROTO_CHUNK_BYTES: u64 = 512 * 1024;
/// 会话文件默认相对路径。
pub const SESSION_FILE_NAME: &str = "telegram.session";

/// 上传路径决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadRoute {
    /// 走 Bot API（`sendDocument`）。
    BotApi,
    /// 走 MTProto。
    MtProto,
    /// 超过 MTProto 上限，发不了。
    TooLarge,
}

impl UploadRoute {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BotApi => "bot_api",
            Self::MtProto => "mtproto",
            Self::TooLarge => "too_large",
        }
    }
}

/// 按字节数选路由。
///
/// 边界取 `<=` 而不是 `<`：2 GiB 整正好是 Bot API 允许的最大值，
/// 判成 MTProto 会让一个本来能发的文件白走一条需要登录态的路径。
pub fn route_for(size_bytes: u64) -> UploadRoute {
    if size_bytes <= BOT_API_LIMIT_BYTES {
        UploadRoute::BotApi
    } else if size_bytes <= MTPROTO_LIMIT_BYTES {
        UploadRoute::MtProto
    } else {
        UploadRoute::TooLarge
    }
}

/// 会话文件状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// 文件不存在。
    Missing,
    /// 文件存在但为空或过短。
    Empty,
    /// 可用的会话。
    Ready {
        /// 文件字节数（仅用于诊断，不含内容）。
        bytes: u64,
    },
}

impl SessionState {
    /// 能不能用来上传。
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// 字符串形式。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Empty => "empty",
            Self::Ready { .. } => "ready",
        }
    }
}

/// 会话文件最小长度。
///
/// MTProto 授权会话序列化后至少几百字节（含 DC 地址、auth_key 256 字节、
/// 若干 id）。低于 64 字节必然是空文件或写了一半——**不能因为「文件存在」
/// 就当可用**，否则每次上传都在协议层报一个看不懂的解码错误。
pub const MIN_SESSION_BYTES: u64 = 64;

/// 检查会话文件。
pub fn session_state(path: &Path) -> SessionState {
    match std::fs::metadata(path) {
        Err(_) => SessionState::Missing,
        Ok(m) if m.len() < MIN_SESSION_BYTES => SessionState::Empty,
        Ok(m) => SessionState::Ready { bytes: m.len() },
    }
}

/// 会话文件默认位置（`data/telegram.session`）。
pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SESSION_FILE_NAME)
}

/// 分块规划。
///
/// 返回每块的 `(offset, len)`。最后一块可以短于 [`MTPROTO_CHUNK_BYTES`]。
/// `size == 0` 返空 vec——空文件不该产生一次零字节上传。
pub fn plan_chunks(size_bytes: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut off = 0u64;
    while off < size_bytes {
        let len = MTPROTO_CHUNK_BYTES.min(size_bytes - off);
        out.push((off, len));
        off += len;
    }
    out
}

/// 分块数（不实际分配）。
pub fn chunk_count(size_bytes: u64) -> u64 {
    size_bytes.div_ceil(MTPROTO_CHUNK_BYTES)
}

/// MTProto 分支的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MtProtoError {
    /// 超过 MTProto 上限。
    #[error("文件 {size} 字节超过 MTProto 上限 {limit} 字节")]
    TooLarge {
        /// 实际大小。
        size: u64,
        /// 上限。
        limit: u64,
    },
    /// 没有可用会话。
    #[error("缺少 MTProto 会话（{state}），请先运行 vigilrecd telegram-login")]
    NoSession {
        /// 会话状态。
        state: &'static str,
    },
    /// 没有 api_id/api_hash。
    #[error("缺少 api_id/api_hash")]
    NoCredentials,
}

impl MtProtoError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "notify.too_large",
            Self::NoSession { .. } => "notify.no_session",
            Self::NoCredentials => "notify.no_credentials",
        }
    }
}

/// 是否该走 MTProto，以及能不能走。
///
/// 返回 `Ok(route)` 表示「按这条路发」；`Err` 表示发不了、原因是什么。
/// `route == TooLarge` 直接返 `Err(TooLarge)`——调用方只需处理一种形状。
pub fn decide(
    size_bytes: u64,
    session: &SessionState,
    has_credentials: bool,
) -> Result<UploadRoute, MtProtoError> {
    match route_for(size_bytes) {
        UploadRoute::BotApi => Ok(UploadRoute::BotApi),
        UploadRoute::TooLarge => Err(MtProtoError::TooLarge {
            size: size_bytes,
            limit: MTPROTO_LIMIT_BYTES,
        }),
        UploadRoute::MtProto => {
            if !has_credentials {
                return Err(MtProtoError::NoCredentials);
            }
            if !session.is_ready() {
                return Err(MtProtoError::NoSession {
                    state: session.as_str(),
                });
            }
            Ok(UploadRoute::MtProto)
        }
    }
}

/// 内联上传（Bot API multipart）的内存预算：50 MiB。
///
/// 取 50 MiB 而不是 2 GiB 的理由见模块文档：`post` 的 body 是 `Vec<u8>`，
/// 内联等于把整个文件读进内存。50 MiB 对「一条告警附一段几十秒的片段」
/// 够用，再大就该走分片流式。
pub const BOT_API_INLINE_LIMIT_BYTES: u64 = 50 * 1024 * 1024;

/// 按「内联预算」选路由。
///
/// 与 [`decide`] 的区别只有一处：`size > inline_limit` 时**即使没超 Bot API
/// 的 2 GiB 也走 MTProto**，因为内联要整文件进内存。`inline_limit` 传
/// [`BOT_API_INLINE_LIMIT_BYTES`] 是默认行为；传 `u64::MAX` 退化成
/// 协议层上限（等价于 [`decide`]）。
///
/// `inline_limit` 会被钳到 [`BOT_API_LIMIT_BYTES`] 以内——Bot API 自己也不收
/// 更大的文件，放开它只会白传一次再被拒。
pub fn decide_with_inline_limit(
    size_bytes: u64,
    inline_limit: u64,
    session: &SessionState,
    has_credentials: bool,
) -> Result<UploadRoute, MtProtoError> {
    let limit = inline_limit.min(BOT_API_LIMIT_BYTES);
    if size_bytes <= limit {
        return Ok(UploadRoute::BotApi);
    }
    // 不能委托给 `decide`：它按 2 GiB 判，会把「50 MiB 以上、2 GiB 以下」
    // 这段又判回 BotApi，正是这里要改掉的。
    if size_bytes > MTPROTO_LIMIT_BYTES {
        return Err(MtProtoError::TooLarge {
            size: size_bytes,
            limit: MTPROTO_LIMIT_BYTES,
        });
    }
    if !has_credentials {
        return Err(MtProtoError::NoCredentials);
    }
    if !session.is_ready() {
        return Err(MtProtoError::NoSession {
            state: session.as_str(),
        });
    }
    Ok(UploadRoute::MtProto)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ready() -> SessionState {
        SessionState::Ready { bytes: 512 }
    }

    #[test]
    fn bot_api_boundary_is_inclusive() {
        assert_eq!(route_for(0), UploadRoute::BotApi);
        assert_eq!(route_for(BOT_API_LIMIT_BYTES), UploadRoute::BotApi);
        assert_eq!(route_for(BOT_API_LIMIT_BYTES + 1), UploadRoute::MtProto);
    }

    #[test]
    fn mtproto_boundary_is_inclusive() {
        assert_eq!(route_for(MTPROTO_LIMIT_BYTES), UploadRoute::MtProto);
        assert_eq!(route_for(MTPROTO_LIMIT_BYTES + 1), UploadRoute::TooLarge);
    }

    #[test]
    fn small_files_never_need_a_session() {
        // 小文件即使完全没有会话也必须能发。
        assert_eq!(
            decide(1024, &SessionState::Missing, false),
            Ok(UploadRoute::BotApi)
        );
    }

    #[test]
    fn large_files_require_credentials_then_session() {
        let big = BOT_API_LIMIT_BYTES + 1;
        assert_eq!(
            decide(big, &ready(), false),
            Err(MtProtoError::NoCredentials)
        );
        assert_eq!(
            decide(big, &SessionState::Missing, true),
            Err(MtProtoError::NoSession { state: "missing" })
        );
        assert_eq!(
            decide(big, &SessionState::Empty, true),
            Err(MtProtoError::NoSession { state: "empty" })
        );
        assert_eq!(decide(big, &ready(), true), Ok(UploadRoute::MtProto));
    }

    #[test]
    fn oversized_is_rejected_before_any_upload() {
        let err = decide(MTPROTO_LIMIT_BYTES + 1, &ready(), true).unwrap_err();
        assert_eq!(err.code(), "notify.too_large");
    }

    #[test]
    fn session_detection_distinguishes_missing_empty_ready() {
        let dir = tempfile::tempdir().unwrap();
        let p = session_path(dir.path());
        assert_eq!(session_state(&p), SessionState::Missing);
        std::fs::write(&p, b"short").unwrap();
        assert_eq!(session_state(&p), SessionState::Empty);
        std::fs::write(&p, vec![0u8; MIN_SESSION_BYTES as usize]).unwrap();
        assert!(session_state(&p).is_ready());
    }

    #[test]
    fn chunk_plan_covers_file_without_gaps_or_overlaps() {
        let size = MTPROTO_CHUNK_BYTES * 3 + 7;
        let plan = plan_chunks(size);
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0], (0, MTPROTO_CHUNK_BYTES));
        assert_eq!(plan[3].0 + plan[3].1, size, "最后一块必须正好收尾");
        let mut expect = 0;
        for (off, len) in &plan {
            assert_eq!(*off, expect, "段间必须无缝");
            expect += len;
        }
        assert_eq!(expect, size);
    }

    #[test]
    fn empty_file_has_no_chunks() {
        assert!(plan_chunks(0).is_empty());
        assert_eq!(chunk_count(0), 0);
    }

    #[test]
    fn chunk_count_matches_plan_length() {
        for size in [
            1u64,
            MTPROTO_CHUNK_BYTES,
            MTPROTO_CHUNK_BYTES + 1,
            10_000_000,
        ] {
            assert_eq!(
                chunk_count(size) as usize,
                plan_chunks(size).len(),
                "{size}"
            );
        }
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            MtProtoError::TooLarge { size: 1, limit: 2 }.code(),
            "notify.too_large"
        );
        assert_eq!(
            MtProtoError::NoSession { state: "missing" }.code(),
            "notify.no_session"
        );
        assert_eq!(MtProtoError::NoCredentials.code(), "notify.no_credentials");
    }

    #[test]
    fn inline_budget_pushes_medium_files_to_mtproto() {
        let big = BOT_API_INLINE_LIMIT_BYTES + 1;
        // 远小于 2 GiB，但超过内联预算 → 走 MTProto。
        assert_eq!(
            decide_with_inline_limit(big, BOT_API_INLINE_LIMIT_BYTES, &ready(), true),
            Ok(UploadRoute::MtProto)
        );
        // 边界取 `<=`：正好等于预算还是内联。
        assert_eq!(
            decide_with_inline_limit(
                BOT_API_INLINE_LIMIT_BYTES,
                BOT_API_INLINE_LIMIT_BYTES,
                &SessionState::Missing,
                false
            ),
            Ok(UploadRoute::BotApi)
        );
    }

    #[test]
    fn inline_budget_is_clamped_to_the_bot_api_limit() {
        // 传 u64::MAX 也不能让 3 GiB 走内联——Bot API 自己收不下。
        let three_gib = 3 * 1024 * 1024 * 1024u64;
        assert_eq!(
            decide_with_inline_limit(three_gib, u64::MAX, &ready(), true),
            Ok(UploadRoute::MtProto)
        );
        // 2 GiB 整 + u64::MAX 预算 → 仍是内联（协议上限内）。
        assert_eq!(
            decide_with_inline_limit(BOT_API_LIMIT_BYTES, u64::MAX, &SessionState::Missing, false),
            Ok(UploadRoute::BotApi)
        );
    }

    #[test]
    fn inline_budget_still_requires_credentials_and_session() {
        let big = BOT_API_INLINE_LIMIT_BYTES + 1;
        assert_eq!(
            decide_with_inline_limit(big, BOT_API_INLINE_LIMIT_BYTES, &ready(), false),
            Err(MtProtoError::NoCredentials)
        );
        assert_eq!(
            decide_with_inline_limit(
                big,
                BOT_API_INLINE_LIMIT_BYTES,
                &SessionState::Missing,
                true
            ),
            Err(MtProtoError::NoSession { state: "missing" })
        );
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(BOT_API_LIMIT_BYTES, 2 * 1024 * 1024 * 1024);
        assert_eq!(MTPROTO_LIMIT_BYTES, 4 * 1024 * 1024 * 1024);
        assert_eq!(MTPROTO_CHUNK_BYTES % 4096, 0, "分块必须页对齐");
    }
}
