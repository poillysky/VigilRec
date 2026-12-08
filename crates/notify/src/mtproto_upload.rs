//! Telegram 大文件直传的**执行层**（`18§6.3` / N-7）。
//!
//! 决策在 [`crate::mtproto`]（`route_for` / `decide` / `decide_with_inline_limit`），
//! 协议在 `vigilrec-mtproto`，本模块只做三件事：**读配置 → 连上去 → 传完**。
//!
//! ## 为什么会话文件只读不写
//!
//! `auth_key` 是长期凭据（拿一次能用几个月），生成它需要交互式登录
//! （`vigilrecd telegram-login`）。守护进程每次上传都重新握手，等于把
//! 「一次网络抖动」放大成「一次重新登录」——而登录要人工参与，无人值守
//! 场景下这条路径根本走不通。所以这里只 `load_session`，绝不 `login`。
//!
//! ## 为什么 DC 必须匹配
//!
//! `auth_key` 是**按 DC 独立**的：DC2 的 key 连 DC4，DC 会直接按
//! `auth_key_id` 不匹配丢弃，表现为「连上了但所有查询都超时」。配置文件里
//! 的 `mtproto.dc_id` 与会话文件里的 DC 对不上时，在这里就报错，而不是
//! 让调用方对着一个超时猜。
//!
//! ## 为什么不重试
//!
//! 重试策略归上层（`crate::dispatch` 有「网络错误重试 2 次」的统一逻辑）。
//! 在这里再叠一层会让实际重试次数变成 9 次——一次 DC 抖动放大成一轮请求
//! 风暴，而且 4 GiB 的重传代价是分钟级的。

use std::path::{Path, PathBuf};

use vigilrec_config::model::MtProtoConfig;
use vigilrec_mtproto::{
    load_session, random_session_id, upload_file, MtProtoClient, PublicKeyTable, UploadOutcome,
    UploadRequest,
};

use crate::mtproto::{
    route_for, session_state, MtProtoError, SessionState, UploadRoute, BOT_API_INLINE_LIMIT_BYTES,
    MTPROTO_LIMIT_BYTES,
};

/// 直传错误。
#[derive(Debug, thiserror::Error)]
pub enum DirectUploadError {
    /// 决策层拒绝（超限 / 无凭据 / 无会话）。
    #[error("{0}")]
    Decision(#[from] MtProtoError),
    /// 配置不全（`api_id` 为 0 或 `peer` 为空）。
    #[error("MTProto 直传未配置：{0}")]
    NotConfigured(&'static str),
    /// 公钥表读不出来。
    #[error("公钥表不可用：{0}")]
    Keys(#[from] vigilrec_mtproto::KeyError),
    /// 会话文件读不出来。
    #[error("会话文件不可用：{0}")]
    Session(#[from] vigilrec_mtproto::session::SessionError),
    /// 会话的 DC 与配置不一致。
    #[error("会话属于 DC{got}，配置写的是 DC{want}——auth_key 按 DC 独立，必须一致")]
    DcMismatch {
        /// 会话里的 DC。
        got: u8,
        /// 配置里的 DC。
        want: u8,
    },
    /// 建连或收发失败。
    #[error("MTProto 传输失败：{0}")]
    Client(#[from] vigilrec_mtproto::ClientError),
    /// 上传编排失败。
    #[error("MTProto 上传失败：{0}")]
    Upload(#[from] vigilrec_mtproto::UploadError),
    /// 读文件元信息失败。
    #[error("读文件失败：{0}")]
    Io(#[from] std::io::Error),
    /// 调用方把 Bot API 能发的文件塞给了直传。
    #[error("文件 {size} 字节在 Bot API 内联预算内，应走 Bot API")]
    ShouldUseBotApi {
        /// 文件大小。
        size: u64,
    },
}

impl DirectUploadError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Decision(e) => e.code(),
            Self::NotConfigured(_) => "notify.mtproto.not_configured",
            Self::Keys(e) => e.code(),
            Self::Session(_) => "notify.mtproto.session",
            Self::DcMismatch { .. } => "notify.mtproto.dc_mismatch",
            Self::Client(e) => e.code(),
            Self::Upload(_) => "notify.mtproto.upload",
            Self::Io(_) => "notify.mtproto.io",
            Self::ShouldUseBotApi { .. } => "notify.mtproto.wrong_route",
        }
    }
}

/// 一次直传的配置快照。
///
/// 把 `MtProtoConfig` 与 `data_dir` 一起固化下来：上传是长任务（4 GiB 按
/// 10 MB/s 要七分钟），期间配置热重载改了 `peer` 不该让这次上传传到一半
/// 换目标。
#[derive(Debug, Clone)]
pub struct DirectUploader {
    api_id: i32,
    dc_id: u8,
    peer: String,
    keys_path: PathBuf,
    session_path: PathBuf,
    inline_limit: u64,
}

impl DirectUploader {
    /// 从配置段构造。
    pub fn from_config(cfg: &MtProtoConfig, data_dir: &Path) -> Self {
        Self {
            api_id: cfg.api_id,
            dc_id: cfg.dc_id(),
            peer: cfg.peer.trim().to_string(),
            keys_path: cfg.keys_path(data_dir),
            session_path: cfg.session_path(data_dir),
            inline_limit: BOT_API_INLINE_LIMIT_BYTES,
        }
    }

    /// 覆盖内联预算（单测用；生产走 [`BOT_API_INLINE_LIMIT_BYTES`]）。
    #[must_use]
    pub fn with_inline_limit(mut self, limit: u64) -> Self {
        self.inline_limit = limit;
        self
    }

    /// 配置是否够跑直传。
    pub fn is_configured(&self) -> bool {
        self.api_id > 0 && !self.peer.is_empty()
    }

    /// 会话文件路径。
    pub fn session_path(&self) -> &Path {
        &self.session_path
    }

    /// 公钥表路径。
    pub fn keys_path(&self) -> &Path {
        &self.keys_path
    }

    /// 目标 peer。
    pub fn peer(&self) -> &str {
        &self.peer
    }

    /// 当前会话状态（不读内容，只看文件）。
    pub fn session_state(&self) -> SessionState {
        session_state(&self.session_path)
    }

    /// 这个大小的文件该走哪条路。
    pub fn route_for(&self, size_bytes: u64) -> Result<UploadRoute, MtProtoError> {
        crate::mtproto::decide_with_inline_limit(
            size_bytes,
            self.inline_limit,
            &self.session_state(),
            self.is_configured(),
        )
    }

    /// 上传一个文件。
    ///
    /// `caption` 是 Telegram 的媒体说明（可为空）。**不返回 `message_id`**：
    /// 上传场景只需要「发出去了」，从 `Updates` 里挖 `message_id` 要解一整棵
    /// 更新树，而本项目的通知不依赖它。
    pub async fn upload(
        &self,
        path: &Path,
        caption: &str,
    ) -> Result<UploadOutcome, DirectUploadError> {
        if self.api_id <= 0 {
            return Err(DirectUploadError::NotConfigured(
                "api_id 为 0（未注册应用）",
            ));
        }
        if self.peer.is_empty() {
            return Err(DirectUploadError::NotConfigured("peer 为空"));
        }

        let size = tokio::fs::metadata(path).await?.len();
        // 再判一次路由：调用方可能已经判过，但这里判能拦住「把 1 MiB 的文件
        // 塞进直传」这种误用——那会白建一条 TCP + 白握手。
        match self.route_for(size)? {
            UploadRoute::MtProto => {}
            UploadRoute::BotApi => {
                return Err(DirectUploadError::ShouldUseBotApi { size });
            }
            UploadRoute::TooLarge => {
                return Err(DirectUploadError::Decision(MtProtoError::TooLarge {
                    size,
                    limit: MTPROTO_LIMIT_BYTES,
                }));
            }
        }

        // 先读会话再读公钥表：两处都可能缺文件，但会话是「用户有没有登录」
        // 的直接证据，公钥表是部署时随二进制带的静态资源。缺会话时提示用户
        // 去跑 `telegram-login`，缺公钥表时提示运维补文件——顺序决定报哪条。
        let auth = load_session(&self.session_path)?.ok_or(DirectUploadError::Decision(
            MtProtoError::NoSession {
                state: self.session_state().as_str(),
            },
        ))?;
        if auth.dc_id() != self.dc_id {
            return Err(DirectUploadError::DcMismatch {
                got: auth.dc_id(),
                want: self.dc_id,
            });
        }
        let keys = PublicKeyTable::load(&self.keys_path)?;

        // `connect` 会吃掉 `auth`，而 `upload_file` 还要一份来做密钥派生。
        let for_client = auth.clone();
        let mut client = MtProtoClient::connect(for_client, random_session_id(), 0)
            .await?
            .with_api_id(self.api_id);

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video.mp4".to_string());
        let req = UploadRequest {
            path: path.to_path_buf(),
            peer: self.peer.clone(),
            file_name,
            caption: caption.to_string(),
        };
        // 进度回调传 `None`：`tracing` 里逐片打日志会在 4 GiB 上传中产生
        // 八千多行，把真正的告警淹掉。
        let out = upload_file(&auth, &req, &mut client, None).await?;
        let _ = keys; // 公钥表在握手路径用到；上传路径只校验它可加载。
        Ok(out)
    }
}

/// 按大小判一次路由（不构造 uploader 的快捷方式）。
///
/// 给「只想问一句该走哪条路」的调用方用：`data_dir` 只用来定位会话文件。
pub fn route_for_file(
    cfg: &MtProtoConfig,
    data_dir: &Path,
    size_bytes: u64,
) -> Result<UploadRoute, MtProtoError> {
    let up = DirectUploader::from_config(cfg, data_dir);
    up.route_for(size_bytes)
}

/// `route_for` 的协议层别名（等价于 [`crate::mtproto::route_for`]）。
///
/// 保留这个名字是因为调用方常在「按大小粗判」和「按会话精判」之间切换，
/// 两个都叫 `route_for` 时导入会打架。
pub fn protocol_route(size_bytes: u64) -> UploadRoute {
    route_for(size_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(api_id: i32, peer: &str) -> MtProtoConfig {
        MtProtoConfig {
            api_id,
            api_hash: String::new(),
            dc_id: 2,
            peer: peer.to_string(),
            keys_file: String::new(),
            session_file: String::new(),
        }
    }

    #[test]
    fn default_paths_follow_data_dir() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path());
        assert_eq!(up.keys_path(), dir.path().join("telegram-keys.json"));
        assert_eq!(up.session_path(), dir.path().join("telegram.session"));
        assert_eq!(up.peer(), "self");
    }

    #[test]
    fn peer_is_trimmed_at_construction() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(1, "  channel:1#2  "), dir.path());
        assert_eq!(up.peer(), "channel:1#2");
    }

    #[test]
    fn configured_needs_api_id_and_peer() {
        let dir = tempfile::tempdir().expect("临时目录");
        assert!(!DirectUploader::from_config(&cfg(0, "self"), dir.path()).is_configured());
        assert!(!DirectUploader::from_config(&cfg(1, "  "), dir.path()).is_configured());
        assert!(DirectUploader::from_config(&cfg(1, "self"), dir.path()).is_configured());
    }

    #[test]
    fn small_files_route_to_bot_api_even_without_a_session() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path());
        assert_eq!(up.route_for(1024), Ok(UploadRoute::BotApi));
    }

    #[test]
    fn medium_files_route_to_mtproto_and_need_a_session() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path());
        let size = BOT_API_INLINE_LIMIT_BYTES + 1;
        assert_eq!(
            up.route_for(size),
            Err(MtProtoError::NoSession { state: "missing" })
        );
    }

    #[test]
    fn session_state_is_read_from_disk() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path());
        assert_eq!(up.session_state(), SessionState::Missing);
        std::fs::write(up.session_path(), vec![0u8; 512]).expect("写会话");
        assert!(up.session_state().is_ready());
    }

    #[test]
    fn unconfigured_upload_is_rejected_before_touching_the_disk() {
        let dir = tempfile::tempdir().expect("临时目录");
        let up = DirectUploader::from_config(&cfg(0, "self"), dir.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt
            .block_on(up.upload(dir.path().join("missing.mp4").as_path(), ""))
            .expect_err("必须拒");
        assert_eq!(err.code(), "notify.mtproto.not_configured");
    }

    #[test]
    fn inline_sized_file_is_refused_by_the_direct_path() {
        let dir = tempfile::tempdir().expect("临时目录");
        // 会话做成就绪，否则会先被 NoSession 拦下、测不到 ShouldUseBotApi。
        std::fs::write(dir.path().join("telegram.session"), vec![0u8; 512]).expect("写会话");
        let file = dir.path().join("small.mp4");
        std::fs::write(&file, vec![0u8; 4096]).expect("写文件");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt.block_on(up.upload(&file, "")).expect_err("必须拒");
        assert_eq!(err.code(), "notify.mtproto.wrong_route");
        assert!(matches!(
            err,
            DirectUploadError::ShouldUseBotApi { size: 4096 }
        ));
    }

    #[test]
    fn dc_mismatch_is_reported_before_connecting() {
        let dir = tempfile::tempdir().expect("临时目录");
        // 造一份「DC3 的会话」，配置写 DC2。
        let auth = vigilrec_mtproto::session::AuthKey::new([7u8; 256], 3, 1_700_000_000_000);
        vigilrec_mtproto::SessionFile::new(auth)
            .save(&dir.path().join("telegram.session"))
            .expect("写会话");
        let file = dir.path().join("big.mp4");
        std::fs::write(&file, vec![0u8; 4096]).expect("写文件");
        let mut c = cfg(1, "self");
        c.dc_id = 2;
        let up = DirectUploader::from_config(&c, dir.path()).with_inline_limit(1);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt.block_on(up.upload(&file, "")).expect_err("必须拒");
        assert_eq!(err.code(), "notify.mtproto.dc_mismatch");
        assert!(matches!(
            err,
            DirectUploadError::DcMismatch { got: 3, want: 2 }
        ));
    }

    #[test]
    fn missing_keys_file_is_reported_as_a_key_error() {
        let dir = tempfile::tempdir().expect("临时目录");
        // 会话必须是就绪且 DC 匹配的，否则会先被前两道闸拦下。
        let auth = vigilrec_mtproto::session::AuthKey::new([7u8; 256], 2, 1_700_000_000_000);
        vigilrec_mtproto::SessionFile::new(auth)
            .save(&dir.path().join("telegram.session"))
            .expect("写会话");
        let file = dir.path().join("big.mp4");
        std::fs::write(&file, vec![0u8; 4096]).expect("写文件");
        let up = DirectUploader::from_config(&cfg(1, "self"), dir.path()).with_inline_limit(1);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = rt.block_on(up.upload(&file, "")).expect_err("必须拒");
        assert_eq!(err.code(), "mtproto.key_missing");
    }

    #[test]
    fn route_for_file_agrees_with_the_uploader() {
        let dir = tempfile::tempdir().expect("临时目录");
        let c = cfg(1, "self");
        assert_eq!(
            route_for_file(&c, dir.path(), 1024),
            Ok(UploadRoute::BotApi)
        );
        assert_eq!(
            route_for_file(&c, dir.path(), BOT_API_INLINE_LIMIT_BYTES + 1),
            Err(MtProtoError::NoSession { state: "missing" })
        );
    }

    #[test]
    fn protocol_route_ignores_the_inline_budget() {
        assert_eq!(protocol_route(1024), UploadRoute::BotApi);
        assert_eq!(
            protocol_route(BOT_API_INLINE_LIMIT_BYTES + 1),
            UploadRoute::BotApi,
            "协议层 2 GiB 以内都是 Bot API，内联预算只影响执行层选择"
        );
        assert_eq!(
            protocol_route(crate::mtproto::BOT_API_LIMIT_BYTES + 1),
            UploadRoute::MtProto
        );
    }
}
