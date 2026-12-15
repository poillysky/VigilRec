//! 接入层协议常量与对外视图类型（`docs/1-架构/04-数据模型与API契约.md`）。
//!
//! 纯数据、无行为：probe 结果、运行态派生视图、取流方案摘要。独立成模块是为了
//! 让 handler 与运行态注册表引用同一份形状，而不互相依赖。

use serde::{Deserialize, Serialize};

use vigilrec_contract::RoomPhase;

/// API 版本（`docs/1-架构/04-数据模型与API契约.md` §6）。破坏性变更才升 major。
pub const API_VERSION: &str = "1.0";
/// 能力矩阵版本：平台列表形状变化时递增，前端据此失效本地缓存。
/// v2：新增 `room_tab_groups`（BIGO 大洲 → 地区），Stripchat/FC2 分类改由矩阵下发。
pub const PLATFORM_MATRIX_VERSION: u32 = 2;
/// 服务名。
pub const SERVICE_NAME: &str = "vigilrecd";

/// 探测结果（`POST /api/rooms/{id}/probe` 的响应体）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// 是否在播。
    pub live: bool,
    /// 直播状态串（public/private/offline/not_found/rate_limited/...）。
    pub live_status: String,
    /// 是否有主播在线（公开/私秀/P2P/群秀都为 `true`）。
    ///
    /// 与 `live_status` 并存：`live_status` 表达平台语义态，本字段回答前端
    /// 最关心的「人在不在」。旧前端只读 `live_status`，不受影响。
    #[serde(default)]
    pub online: bool,
    /// 在线二级形态（`lobby`/`private`/`p2p`/`group_show`；非在线为空串）。
    #[serde(default)]
    pub online_kind: String,
    /// 主播名。
    pub host_name: Option<String>,
    /// 房间标题。
    pub room_name: Option<String>,
    /// 封面图地址（原站 URL；空则前端走占位块）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cover: Option<String>,
    /// 取流方案摘要（protocol/format/quality）。
    pub stream_plan: Option<StreamPlanTag>,
    /// 解析取流地址失败的原因（成功时 `None`）。
    ///
    /// 只由 `POST /api/platforms/{id}/test` 填充：那个接口的用途是「配置完
    /// 当场验证」，而「在播但取不到流」与「链接都不通」是两种完全不同的故障，
    /// 折进同一个 error 会让用户分不清该查 Cookie 还是查链接。房间级 probe
    /// 仍然只报 `probe_failed`——那里失败会进状态机退避，语义已足够。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stream_error: Option<String>,
}

/// 半糖签名自检结果（`POST /api/agora/sign_test`）。
///
/// **不回传 token 本体**：token 是可直接进房的凭据，一律不进日志/文档/git；
/// 这里只回前缀与长度，足够确认「签发链路通了」，又不会把凭据带出进程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgoraSignTestResult {
    /// 实际签发的频道。
    pub channel: String,
    /// 实际使用的 uid（`uid` 传空时由身份文件补全）。
    pub uid: String,
    /// 签发返回的 app id。
    pub app_id: String,
    /// token 前缀（前 8 个字符，仅用于确认 `007e` 开头）。
    pub token_prefix: String,
    /// token 总长度。
    pub token_len: usize,
    /// 本次签发耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 取流方案摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPlanTag {
    /// 协议（hls/flv/direct/webrtc）。
    pub protocol: String,
    /// 容器/格式（mp4/flv/ts）。
    pub format: String,
    /// 画质标签。
    pub quality: String,
}

/// 房间运行态（只读派生，**不持久化**，重启后重建）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomRuntimeView {
    /// 房间过程状态（`contract::RoomPhase`）。
    ///
    /// 序列化仍是原字符串（`"Idle"`/`"Recording"`/…），前端按字符串消费的
    /// 口径一个字节都不变；枚举化只让 Rust 侧写入/比较不再手拼字面量。
    /// 反序列化遇到未知值落 [`RoomPhase::Idle`]（不 panic，见 `room_phase.rs`）。
    pub state: RoomPhase,
    /// 直播状态。
    pub live_status: String,
    /// 是否有主播在线（公开/私秀/P2P/群秀都为 `true`）。
    #[serde(default)]
    pub online: bool,
    /// 在线二级形态（`lobby`/`private`/`p2p`/`group_show`；非在线为空串）。
    #[serde(default)]
    pub online_kind: String,
    /// 主播名。
    pub host_name: String,
    /// 房间标题。
    pub room_name: String,
    /// 封面图**原始外站 URL**（`Probe::cover` 原样存，不做改写）。
    ///
    /// 存原 URL 而不是 `/api/cover?...`：改写是展示层的事，前端换域名/换端点
    /// 时不该要求后端跟着改。前端拿 `coverUrl()` 包装一次即可。
    pub cover: Option<String>,
    /// 平台内部 ID（当前仅 stripchat `modelId`，落 `rooms` 表同名字段）。
    ///
    /// 引擎每轮把它塞进 `AdapterCtx`，适配器据此走「按 ID 查询」；主播改名后
    /// 用户名失效也不影响探测（docs/04 §4）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_model_id: Option<String>,
    /// 平台侧房间类型（鲍鱼 App 枚举：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级）。
    ///
    /// 由探测链路写入（`Probe::plat_room_type`），0=免费（前端不渲染徽标）。
    /// 与封面同款「None 不覆盖」语义：其它平台不写，鲍鱼离线后仍显示最后
    /// 已知类型（redb `rooms` 表持久化）。
    #[serde(default)]
    pub room_type: i64,
    /// 当前取流方案。
    pub stream_plan: Option<StreamPlanTag>,
    /// 当前会话 id。
    pub current_session: Option<u64>,
    /// 最近一次错误。
    pub last_error: Option<ErrorBriefView>,
    /// 是否允许通知。
    pub notify_enabled: bool,
    /// 是否已武装（开启监控）：武装后主播一开播就自动录制；停止监控即解除。
    ///
    /// 与 `enabled` 的区别：`enabled` 是「要不要探这个房间」，`armed` 是
    /// 「探到在播要不要录」。新加房间默认不武装（只监控不录）。
    #[serde(default)]
    pub armed: bool,
    /// 录制中实时进度（未录制为 `None`）。
    ///
    /// 与参考实现 `recorder {bytes, segments, gaps, duration}` 同口径：引擎在录制
    /// 期间按秒采样写盘账本写入，前端「正在录制」显示字节、「已录制」显示时长。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorder: Option<RecorderProgressView>,
}

/// 录制中实时进度（只读派生）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderProgressView {
    /// 当前会话 id。
    pub session_id: u64,
    /// 已写字节。
    pub bytes: u64,
    /// 已写分片数。
    pub segments: u64,
    /// 已知缺口数。
    pub gaps: u64,
    /// 已录时长（毫秒）。
    pub duration_ms: u64,
}

/// 最近一次错误（对外形状）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBriefView {
    /// 错误码。
    pub code: String,
    /// 错误消息。
    pub message: String,
    /// 发生时刻（ms）。
    pub at: i64,
}
