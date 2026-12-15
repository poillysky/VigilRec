//! 录制引擎 / 后处理控制接缝。

use std::path::Path;

use crate::error::ApiError;

use super::types::{AgoraSignTestResult, ProbeResult};

/// 添加房间时的平台预校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomPrecheck {
    /// 该平台没有预校验能力（默认），照原流程添加。
    Skipped,
    /// 平台确认目标存在，附带内部 ID（落 `RoomRecord.source_model_id`）。
    Confirmed(String),
    /// 平台**精确**回答目标不存在（不是网络故障）——拒绝添加。
    Missing,
}

/// 录制引擎接缝。
///
/// 用 `#[async_trait]` 而非原生 `async fn`：`AppState` 里存的是 `Arc<dyn RoomControl>`，
/// 原生 async trait 方法不是 dyn 兼容的，`Arc<dyn ...>` 直接编译失败。
#[async_trait::async_trait]
pub trait RoomControl: Send + Sync {
    /// 添加房间前的轻量预校验（可选能力，默认跳过）。
    ///
    /// 只有实现了「一次请求换回内部 ID」的平台才值得做（当前是 Stripchat 的
    /// `/api/front/users/user-ids/{username}`）。返回 [`RoomPrecheck::Missing`]
    /// 才拒绝添加；上游抖动/限流一律 `Skipped` 放行——把用户挡在门外比加错
    /// 一个名字更糟（docs/04 §5 硬规则 2）。
    async fn precheck_room(&self, _platform: &str, _url: &str) -> Result<RoomPrecheck, ApiError> {
        Ok(RoomPrecheck::Skipped)
    }

    /// 开始录制一个房间。
    async fn start(&self, room_id: &str) -> Result<(), ApiError>;
    /// 停止录制一个房间。
    async fn stop(&self, room_id: &str) -> Result<(), ApiError>;
    /// 该房间是否还有录制任务在跑（含取消后仍在收尾、句柄未摘的）。
    ///
    /// `stop` 只发取消信号、不摘句柄，任务收尾期间仍算「在跑」。控制端点在
    /// `stop` 之后据此决定要不要立刻写回 Idle：还在跑就别抢跑（收尾还会写
    /// 运行态），交给任务自己收尾按 token 写。没接引擎时默认 `false`。
    fn is_running(&self, _room_id: &str) -> bool {
        false
    }
    /// 只开启监控（武装），不立刻探测/开录。
    ///
    /// 语义是「这个主播开播就录」：房间离线时也能开，等调度器探到在播再拉起。
    /// 没接引擎时退回 `start`，行为与旧版一致。
    async fn arm(&self, room_id: &str) -> Result<(), ApiError> {
        self.start(room_id).await
    }
    /// 立即探测一次。
    async fn probe(&self, room_id: &str) -> Result<ProbeResult, ApiError>;

    /// 轻量探测：只回答「在播吗」，跳过流协议解析。
    ///
    /// 开录前预检只需要 `live`；对 BIGO 这类走 native 握手的平台，
    /// resolve 可能要等约 10 秒，预检不该为此阻塞。默认委托 `probe`，
    /// 没接引擎时行为与 `probe` 一致。
    async fn probe_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe(room_id).await
    }

    /// 用某平台的适配器试跑一条链接（不建房间、不落库、不改运行态）。
    ///
    /// 默认实现返回 503：平台自检是「配置完当场验证」的入口，没接引擎时
    /// 宁可明确报不可用，也不要退回一个假成功——那会让用户以为 Cookie 配对了。
    async fn test_platform(&self, _platform: &str, _url: &str) -> Result<ProbeResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 现场签发一次半糖（kiwi）Agora token（自检用，走多彩游客身份 + 9648 节点池）。
    ///
    /// 默认实现返回 503，理由与 `test_platform` 一致：签名依赖多采身份与
    /// 8003/9648 链路，没接引擎时返回假成功会让用户误以为身份配置可用。
    async fn agora_sign_test(
        &self,
        _channel: &str,
        _uid: &str,
    ) -> Result<AgoraSignTestResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 密钥表只读快照。
    ///
    /// 默认实现返回 503：密钥表在引擎内存里，没接引擎时返回空表会让人以为
    /// 「一条密钥都没有」，而真相是「这个接缝没接」。
    fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 写入/覆盖一条密钥。`pdkey` 与 `keystream` 至少给一个。
    fn mouflon_insert(
        &self,
        _pkey: &str,
        _pdkey: Option<&str>,
        _keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 删一条密钥，返回是否真的删掉了。
    fn mouflon_remove(&self, _pkey: &str) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 立刻从 Worker 同步一次，返回新增条数。
    async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 列出鲍鱼子平台（聚合平台的会员账号下有哪些子站）。
    ///
    /// 默认实现返回 503，理由与 `test_platform` 一致：返回空表在 UI 上就是
    /// 「一个子平台都没有」，用户会去怀疑账号；真相是这个接缝没接。
    async fn baoyu_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 拉某子平台的房间列表（`keyword` 为空表示全部）。
    async fn baoyu_rooms(
        &self,
        _plat_id: i64,
        _keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 用当前保存的账号密码强制登录一次（「账号登录」按钮）。
    async fn baoyu_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 强制走游客登录一次（「游客登录」按钮）。
    async fn baoyu_guest_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 当前登录态快照（只读缓存，不触发登录）。
    async fn baoyu_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// Pandatv 强制账密登录（「账号登录」按钮）。
    async fn pandatv_login(&self) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// Pandatv 登录态三态（`/v1/member/login_info`）。
    async fn pandatv_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::pandatv::LoginState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// SOOP 强制账密登录（`LoginAction.php`，含官方复检）。
    async fn soop_login(&self) -> Result<vigilrec_sources::adapters::soop::LoginState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// SOOP 登录态两态+网络位（`get_private_info.php`）。
    async fn soop_state(&self) -> Result<vigilrec_sources::adapters::soop::LoginState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// SOOP 动态分类树（一级+二级分类，接口下发）。
    async fn soop_categories(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::soop::SoopCategoryTheme>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多采子平台列表（复用鲍鱼聚合平台；多彩=449 同一后端）。
    async fn duocai_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩某子平台的房间列表。
    async fn duocai_rooms(
        &self,
        _plat_id: i64,
        _keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩账号强制登录。
    async fn duocai_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩游客登录。
    async fn duocai_guest_login(&self) -> Result<bool, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 多彩登录态快照。
    async fn duocai_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// BIGO 官网在线房间列表（`tab` 已由接入层校验过大写白名单）。
    async fn bigo_rooms(
        &self,
        _tab: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::bigo::BigoRoom>, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// Stripchat 在线房间列表（`tab` 已由接入层校验过小写白名单；`sort` 已归一，
    /// `tag` 已校验为字母数字或空串）。
    async fn stripchat_rooms(
        &self,
        _tab: &str,
        _sort: &str,
        _tag: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<
        (
            Vec<vigilrec_sources::adapters::stripchat::StripchatRoom>,
            u64,
        ),
        ApiError,
    > {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// FC2 在线房间列表（`tab` 已由接入层校验过小写白名单）。
    async fn fc2_rooms(
        &self,
        _tab: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::fc2::Fc2Room>, u64), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    /// 通用在线房间列表（Chaturbate / Cam4 等有列表接口的平台）。
    ///
    /// 默认 503：没接录制引擎时绝不用空列表冒充「没有在线房间」。
    async fn nsfw_rooms(
        &self,
        _platform: &str,
        _tab: &str,
        _region: &str,
        _limit: u32,
        _offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::RoomSummary>, u64), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }
}

/// 后处理接缝。
#[async_trait::async_trait]
pub trait PostControl: Send + Sync {
    /// 对某个成品跑一遍后处理流水线。
    async fn run_artifact(&self, artifact_id: &str) -> Result<(), ApiError>;

    /// 删除一条成品录制，必须经 PostQueue 四权守卫（cancel / busy）。
    ///
    /// 默认实现返回 503：没接后处理服务时，handler 不退回自己 `remove_file`
    /// ——那会绕过四权守卫，在后处理写盘时删文件留下半截产物。
    async fn delete_artifact(&self, _path: &Path) -> Result<(), ApiError> {
        Err(ApiError::unavailable("后处理服务"))
    }
}

/// 未接引擎时的空实现：一律 503。
#[derive(Debug, Default)]
pub struct NoopControl;

#[async_trait::async_trait]
impl RoomControl for NoopControl {
    async fn start(&self, _room_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    async fn stop(&self, _room_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }

    async fn probe(&self, _room_id: &str) -> Result<ProbeResult, ApiError> {
        Err(ApiError::unavailable("录制引擎"))
    }
}

#[async_trait::async_trait]
impl PostControl for NoopControl {
    async fn run_artifact(&self, _artifact_id: &str) -> Result<(), ApiError> {
        Err(ApiError::unavailable("后处理服务"))
    }
}
