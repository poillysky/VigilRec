//! 领域模型（`docs/1-架构/04-数据模型与API契约.md` §2）。
//!
//! 这里的结构体是**落库形态**，与 API 返回形态区分开：
//!
//! - `Room` 的 `runtime` 是只读派生（04§2.1 明确「运行态不持久化，重启后重建」），
//!   所以落库的 [`RoomRecord`] 不含 runtime，运行时态由 `crates/capture` 的
//!   `RoomActor` 持有。
//! - 时间一律 `i64` 毫秒（UTC），与 `vigilrec_state::layout` 的口径一致。
//! - 枚举用 `#[serde(rename_all = "snake_case")]`：落库字符串是 reconcile 的
//!   唯一事实来源，大小写漂移会让「找所有 recording 的会话」这类查询漏记录。
//!
//! # 为什么不直接复用 `vigilrec_config::RoomConfig`
//!
//! `RoomConfig` 是**配置**（用户手写的 YAML 字段），`RoomRecord` 是**状态库快照**
//! （配置 + 首次见到的归一 id + 探测摘要）。把配置结构体塞进 DB 会让「配置改了
//! 但 DB 里还是旧值」变成两个真相源；这里只存派生出来的稳定 id 与统计量，
//! 配置本身仍以 `config.yml` 为唯一权威。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 房间阶段（与 `crates/capture/src/actor.rs` 的 `RoomPhase` 同构）。
///
/// 独立定义而不复用，是因为 `state` 不能依赖 `capture`（依赖方向见
/// `docs/1-架构/03-目录结构.md` §2：`capture → state`）。两处漂移由
/// `phase_roundtrip` 测试守住字符串口径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomState {
    /// 空闲，等待下一轮探测。
    Idle,
    /// 探测中。
    Probing,
    /// 解析取流地址中。
    Resolving,
    /// 启动录制中。
    Starting,
    /// 录制中。
    Recording,
    /// 收尾中。
    Finalizing,
    /// 退避等待。
    Backoff,
    /// 暂停（磁盘低水位等）。
    Paused,
}

impl RoomState {
    /// 字符串形态（落库/API/日志统一口径）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Probing => "probing",
            Self::Resolving => "resolving",
            Self::Starting => "starting",
            Self::Recording => "recording",
            Self::Finalizing => "finalizing",
            Self::Backoff => "backoff",
            Self::Paused => "paused",
        }
    }

    /// 解析字符串；未知值返回 `None`（不 panic，坏数据不该让启动失败）。
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "idle" => Self::Idle,
            "probing" => Self::Probing,
            "resolving" => Self::Resolving,
            "starting" => Self::Starting,
            "recording" => Self::Recording,
            "finalizing" => Self::Finalizing,
            "backoff" => Self::Backoff,
            "paused" => Self::Paused,
            _ => return None,
        })
    }

    /// 是否占着录制槽位（用于重启时判断「这个房间是不是被上一进程遗弃了」）。
    pub fn holds_slot(self) -> bool {
        matches!(
            self,
            Self::Resolving | Self::Starting | Self::Recording | Self::Finalizing
        )
    }
}

/// 会话状态（`docs/1-架构/04-数据模型与API契约.md` §2.2）。
///
/// 比 `crates/capture/src/recover.rs` 的 `SessionState` 多 `Paused`（磁盘低水位
/// 主动暂停，与「异常中断」是两回事：暂停的会话重启后可以续，中断的要收尾）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// 录制中。
    Recording,
    /// 正常收尾完成。
    Completed,
    /// 异常中断（崩溃/致命错误），重启后要收尾归档。
    Interrupted,
    /// 已暂停（磁盘水位），重启后可续录。
    Paused,
    /// 已判失败（无可归档内容）。
    Failed,
}

impl SessionStatus {
    /// 字符串形态。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Paused => "paused",
            Self::Failed => "failed",
        }
    }

    /// 是否已终结（终结态不再被恢复流程改写）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    /// 重启后是否需要收尾（正在写 / 已中断）。
    ///
    /// `Paused` 不算——暂停是主动行为，续录即可，不该被当成崩溃收尾。
    pub fn needs_finalize(self) -> bool {
        matches!(self, Self::Recording | Self::Interrupted)
    }
}

/// 分片状态（§2.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegStatus {
    /// 已落盘。
    Present,
    /// 永久跳过（源已逐出/重试耗尽），缺口账本已记。
    Skipped,
    /// 下载失败但还可重试。
    Failed,
}

impl SegStatus {
    /// 字符串形态。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

/// 后处理任务状态（§2.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// 待执行。
    Pending,
    /// 执行中（持有 claim）。
    Running,
    /// 已完成。
    Done,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl TaskStatus {
    /// 字符串形态。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否终结。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// 房间快照（落库形态，不含运行态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomRecord {
    /// 稳定 id = `hex(blake3(归一化 live_url))[..32]`（§2.6）。
    pub id: String,
    /// 原始直播间 URL（用户写的那个，不归一，便于回显）。
    pub live_url: String,
    /// 平台标识（小写）。
    pub platform: String,
    /// 域 Profile 名；`None` = 内置 `default`。
    pub profile: Option<String>,
    /// 是否参与定时探测。
    pub enabled: bool,
    /// 是否开启自动录制（武装状态）。
    ///
    /// 持久化后进程重启仍生效：否则 24h 监控会在每次重启后退化成「只探测不录」。
    /// 新增房间默认 `false`（加房不等于开录），只有显式 `start`/`arm` 才置真。
    #[serde(default)]
    pub armed: bool,
    /// 用户备注名（`config.yml` 的 `rooms[].name`）。
    #[serde(default)]
    pub name: String,
    /// 主播名（最近一次探测结果）。
    pub host_name: String,
    /// 历次用过的旧主播名（不含当前名，最近使用的在末尾）。
    #[serde(default)]
    pub host_aliases: Vec<String>,
    /// 房间标题（最近一次探测结果）。
    pub room_name: String,
    /// 封面原 URL（各平台外站地址，展示时仍走 `/api/cover`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// 平台内部 ID（当前仅 stripchat `modelId`）。
    ///
    /// 探测成功时回填；有了它就能改走 `v2/broadcasts/{id}` 查询，主播改名后
    /// 不再因旧用户名查不到而被误判「不存在」（docs/04 §4）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_model_id: Option<String>,
    /// 平台侧房间类型（鲍鱼 App 枚举：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级）。
    ///
    /// 0 兼作「未知/免费」缺省值：其它平台恒 0，不渲染徽标。
    #[serde(default)]
    pub room_type: i64,
    /// 上次已知直播状态（`LiveStatus::as_str()` 线上值）。
    #[serde(default)]
    pub last_live_status: String,
    /// 账号/房间不存在（`not_found`）已确认摘队的时刻（ms）。
    ///
    /// 非空即「终态」：调度器跳过该房间不再探测，重启后仍生效；满 24h 由
    /// 调度器自动解除一次（见 docs/04 §2.1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<i64>,
    /// 首次入库时间（ms）。
    pub created_at: i64,
    /// 最近一次探测时间（ms）。
    pub probed_at: i64,
    /// 最近一次元数据更新时间（ms）。
    #[serde(default)]
    pub updated_at: i64,
    /// 累计录制会话数。
    pub session_count: u64,
    /// 最近一次错误摘要。
    pub last_error: Option<ErrorBrief>,
}

/// 错误摘要（对外展示，不含堆栈）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBrief {
    /// 错误码（见 `docs/3-专题/19-附录.md` §15.2）。
    pub code: String,
    /// 中文可读消息。
    pub message: String,
    /// 发生时间（ms）。
    pub at: i64,
}

impl ErrorBrief {
    /// 构造。
    pub fn new(code: impl Into<String>, message: impl Into<String>, at: i64) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            at,
        }
    }
}

/// 一次连续录制的会话记录（§2.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// 会话 id（`u64`，单调递增，来自状态库自增序列）。
    pub id: u64,
    /// 所属房间。
    pub room_id: String,
    /// 会话序号（同房间内递增，用于排序与 `run_id` 关系）。
    pub seq: u64,
    /// 本次连续录制运行（run）的首片会话 id。
    ///
    /// 一个 run = 首次开录的会话 + 其后所有阈值切分出的续录会话；
    /// `run_id == id` 表示这是 run 的第一片。
    pub run_id: u64,
    /// 分片号（1 起）。
    pub part_no: u32,
    /// 协议（hls/flv/direct/webrtc）。
    pub protocol: String,
    /// 平台。
    pub platform: String,
    /// 主播名（冗余存，避免收尾时还要回查 rooms）。
    pub host_name: String,
    /// 域 Profile。
    pub profile: Option<String>,
    /// 开始时间（ms）。
    pub started_at: i64,
    /// 结束时间（ms）；`None` = 还没收尾。
    pub ended_at: Option<i64>,
    /// 状态。
    pub status: SessionStatus,
    /// 媒体文件路径。
    pub media_path: String,
    /// 索引文件路径。
    pub index_path: String,
    /// 已落盘字节数。
    pub total_bytes: u64,
    /// 已落盘分片数。
    pub segment_count: u64,
    /// 缺口统计（缺失分片数）。
    pub missing_seqs: u64,
    /// 缺口统计（缺口段数）。
    pub gap_count: u64,
    /// 收尾后关联的成品 id。
    pub artifact_id: Option<String>,
    /// 被哪个成品消费（合并后回填，防重复合并）。
    pub merged_into: Option<String>,
    /// 切分原因（阈值/不连续/中断），首片为 `None`。
    pub split_reason: Option<String>,
}

impl SessionRecord {
    /// 是否还在写（收尾流程不该动它）。
    pub fn is_active(&self) -> bool {
        self.status == SessionStatus::Recording
    }

    /// 时长（ms）；未收尾时按「到现在」算。
    pub fn duration_ms(&self, now_ms: i64) -> i64 {
        let end = self.ended_at.unwrap_or(now_ms);
        (end - self.started_at).max(0)
    }
}

/// 分片记录（§2.3）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentRecord {
    /// 所属会话。
    pub session_id: u64,
    /// 归一序号。
    pub seq: u64,
    /// 字节数。
    pub bytes: u64,
    /// 时长（ms）。
    pub duration_ms: u64,
    /// 内容哈希（可选，`xxh3`/`blake3` 前 8 字节 hex）。
    pub hash: Option<String>,
    /// 状态。
    pub status: SegStatus,
    /// 相对会话目录的文件名；`None` = 内联在媒体文件里（本项目常态）。
    pub file: Option<String>,
    /// 在媒体文件里的字节偏移（`FragmentMeta.offset`）。
    pub offset: Option<u64>,
    /// tfdt 是否被补丁过。
    pub tfdt_patched: bool,
}

/// 成品记录（§2.4）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    /// 成品 id。
    pub id: String,
    /// 来源会话（合并时取组内最后一片）。
    pub session_id: u64,
    /// 所属房间。
    pub room_id: String,
    /// 成品绝对路径。
    pub path: String,
    /// 字节数。
    pub size_bytes: u64,
    /// 时长（ms）。
    pub duration_ms: u64,
    /// 容器（mp4/flv）。
    pub container: String,
    /// 是否通过完整性校验。
    pub verified: bool,
    /// 质量校验判定为可疑（`crates/capture/src/suspect.rs` 的旁路标记同步进来，
    /// 用于前端展示与淘汰排序；**DB 字段不是唯一真相**，文件侧 `.suspect`
    /// 才是——DB 可能因为崩溃丢一次写）。
    pub suspect: bool,
    /// 创建时间（ms）。
    pub created_at: i64,
    /// 关联后处理任务 id。
    pub post_tasks: Vec<String>,
    /// 合并了哪些会话（按 `part_no` 顺序）。
    pub source_sessions: Vec<u64>,
}

/// 后处理任务节点（§2.5）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskNode {
    /// 节点名（模块 id）。
    pub name: String,
    /// 节点参数（DAG 里的原始 JSON）。
    pub params: serde_json::Value,
    /// 节点状态。
    pub status: TaskStatus,
    /// 节点配置指纹（参数+连线的组合哈希）。
    ///
    /// 重跑时对比「该节点配置变没变」：没变且上次成功可跳过，变了才重跑。
    /// **不存原始 params/wiring**——那些在 `pipeline.json` 已是权威。
    pub config_fingerprint: Option<String>,
}

/// 后处理任务（§2.5）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    /// 任务 id。
    pub id: String,
    /// 关联成品。
    pub artifact_id: String,
    /// DAG 节点。
    pub pipeline: Vec<TaskNode>,
    /// 状态。
    pub status: TaskStatus,
    /// 当前节点索引（续跑用）。
    pub cursor: usize,
    /// 进度 0..=1。
    pub progress: f32,
    /// 错误消息。
    pub error: Option<String>,
    /// claim 持有者（进程标识 + 启动时间），空 = 无人持有。
    pub claim: Option<String>,
    /// 心跳时间（ms），`Running` 任务靠它判活。
    pub heartbeat_at: i64,
    /// 创建时间（ms）。
    pub created_at: i64,
    /// 更新时间（ms）。
    pub updated_at: i64,
}

impl TaskRecord {
    /// 是否可按 `cursor` 续跑。
    pub fn resumable(&self) -> bool {
        !self.status.is_terminal() && self.cursor < self.pipeline.len()
    }
}

/// 事件记录（§7.2 `events` 表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// 单调序号。
    pub seq: u64,
    /// 时间（ms）。
    pub at: i64,
    /// 级别（info/warn/error）。
    pub level: String,
    /// 事件类型（如 `session.started`/`artifact.ready`）。
    pub kind: String,
    /// 房间 id（可空，全局事件无房间）。
    pub room_id: Option<String>,
    /// 会话 id（可空）。
    pub session_id: Option<u64>,
    /// 中文可读消息。
    pub message: String,
    /// 结构化附加字段。
    pub detail: BTreeMap<String, String>,
}

impl EventRecord {
    /// 构造。
    pub fn new(
        seq: u64,
        at: i64,
        level: impl Into<String>,
        kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            seq,
            at,
            level: level.into(),
            kind: kind.into(),
            room_id: None,
            session_id: None,
            message: message.into(),
            detail: BTreeMap::new(),
        }
    }

    /// 挂房间。
    pub fn with_room(mut self, room_id: impl Into<String>) -> Self {
        self.room_id = Some(room_id.into());
        self
    }

    /// 挂会话。
    pub fn with_session(mut self, session_id: u64) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// 加一条明细。
    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.detail.insert(key.into(), value.into());
        self
    }
}

/// 归一化直播间 URL 并算稳定 id（§2.6）。
///
/// 归一化 = 小写 scheme 与 host、去默认端口、去 query 里的追踪参数、
/// 去 fragment、去尾斜杠。**保留**其它 query（部分平台靠 query 区分房间）。
pub fn normalize_live_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut url) = url::Url::parse(trimmed) else {
        // 解析不了就退化成「去空白 + 去尾斜杠」，至少保证同一串输入同一 id
        return trimmed.trim_end_matches('/').to_string();
    };
    let _ = url.set_scheme("https");
    // host 已被 `Url` 小写化；默认端口自动省略
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        let mut q = url.query_pairs_mut();
        q.clear();
        for (k, v) in &kept {
            q.append_pair(k, v);
        }
    }
    url.set_fragment(None);
    let s = url.as_str().trim_end_matches('/').to_string();
    s
}

/// 追踪参数黑名单（不影响房间身份的那些）。
fn is_tracking_param(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "utm_source"
            | "utm_medium"
            | "utm_campaign"
            | "utm_term"
            | "utm_content"
            | "spm"
            | "from"
            | "share_source"
            | "share_medium"
            | "share_plat"
            | "share_session_id"
            | "share_tag"
            | "timestamp"
            | "_t"
            | "is_retry"
    )
}

/// 历史主播名上限（防止异常平台反复改名把表撑大）。
pub const MAX_HOST_ALIASES: usize = 50;

/// 记录一次主播名变更：旧名进历史（去重、最近使用在末尾），当前名更新。
///
/// 空名不算变更（离线探测拿不到名字时不能把当前名抹掉）；改名后若新名恰好
/// 是某个旧名，则从历史里移除，保证「历史 = 曾经用过且当前没用」。
pub fn record_host_name(current: &mut String, aliases: &mut Vec<String>, new_name: &str) -> bool {
    let new_name = new_name.trim();
    if new_name.is_empty() || current == new_name {
        return false;
    }
    if !current.is_empty() {
        if let Some(pos) = aliases.iter().position(|a| a == current) {
            aliases.remove(pos);
        }
        aliases.push(current.clone());
    }
    aliases.retain(|a| a != new_name);
    if aliases.len() > MAX_HOST_ALIASES {
        let overflow = aliases.len() - MAX_HOST_ALIASES;
        aliases.drain(..overflow);
    }
    new_name.clone_into(current);
    true
}

/// 房间稳定 id：`hex(blake3(归一化 url))` 前 32 个 hex 字符（16 字节）。
pub fn room_id_for(raw_url: &str) -> String {
    let normalized = normalize_live_url(raw_url);
    let digest = blake3::hash(normalized.as_bytes());
    let hex = digest.to_hex();
    hex.as_str()[..32].to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn room_state_roundtrip() {
        for s in [
            RoomState::Idle,
            RoomState::Probing,
            RoomState::Resolving,
            RoomState::Starting,
            RoomState::Recording,
            RoomState::Finalizing,
            RoomState::Backoff,
            RoomState::Paused,
        ] {
            assert_eq!(RoomState::parse(s.as_str()), Some(s));
        }
        assert_eq!(RoomState::parse("nope"), None);
    }

    #[test]
    fn room_state_matches_capture_phase_strings() {
        // 与 `crates/capture/src/actor.rs` 的 `RoomPhase::as_str` 逐字对齐
        let expected = [
            "idle",
            "probing",
            "resolving",
            "starting",
            "recording",
            "finalizing",
            "backoff",
            "paused",
        ];
        let actual = [
            RoomState::Idle.as_str(),
            RoomState::Probing.as_str(),
            RoomState::Resolving.as_str(),
            RoomState::Starting.as_str(),
            RoomState::Recording.as_str(),
            RoomState::Finalizing.as_str(),
            RoomState::Backoff.as_str(),
            RoomState::Paused.as_str(),
        ];
        assert_eq!(actual, expected);
    }

    #[test]
    fn holds_slot_only_for_working_states() {
        assert!(RoomState::Recording.holds_slot());
        assert!(RoomState::Finalizing.holds_slot());
        assert!(!RoomState::Idle.holds_slot());
        assert!(!RoomState::Paused.holds_slot());
        assert!(!RoomState::Backoff.holds_slot());
    }

    #[test]
    fn session_status_predicates() {
        assert!(SessionStatus::Completed.is_terminal());
        assert!(SessionStatus::Failed.is_terminal());
        assert!(!SessionStatus::Recording.is_terminal());
        assert!(!SessionStatus::Paused.is_terminal());

        assert!(SessionStatus::Recording.needs_finalize());
        assert!(SessionStatus::Interrupted.needs_finalize());
        assert!(
            !SessionStatus::Paused.needs_finalize(),
            "暂停是主动行为，不该被当崩溃收尾"
        );
        assert!(!SessionStatus::Completed.needs_finalize());
    }

    #[test]
    fn url_normalization_drops_tracking_and_case() {
        let a = normalize_live_url("https://Live.Douyin.com/12345/?utm_source=x&spm=y");
        assert_eq!(a, "https://live.douyin.com/12345");
        let b = normalize_live_url("HTTPS://live.douyin.com/12345");
        assert_eq!(b, "https://live.douyin.com/12345");
        assert_eq!(
            room_id_for("https://Live.Douyin.com/12345/?utm_source=x"),
            room_id_for("https://live.douyin.com/12345")
        );
    }

    #[test]
    fn url_normalization_keeps_meaningful_query() {
        // 部分平台靠 query 区分房间，不能一刀切全删
        let a = normalize_live_url("https://example.com/live?room_id=42&utm_medium=feed");
        assert_eq!(a, "https://example.com/live?room_id=42");
        assert_ne!(
            room_id_for("https://example.com/live?room_id=42"),
            room_id_for("https://example.com/live?room_id=43")
        );
    }

    #[test]
    fn url_normalization_survives_garbage() {
        assert_eq!(normalize_live_url("  not a url  "), "not a url");
        assert_eq!(normalize_live_url("not a url///"), "not a url");
        // 同一串垃圾必须得到同一 id
        assert_eq!(room_id_for("garbage"), room_id_for(" garbage "));
    }

    #[test]
    fn room_id_is_32_hex_chars() {
        let id = room_id_for("https://live.douyin.com/12345");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn session_duration_uses_now_when_open() {
        let mut s = SessionRecord {
            id: 1,
            room_id: "r".into(),
            seq: 1,
            run_id: 1,
            part_no: 1,
            protocol: "hls".into(),
            platform: "douyin".into(),
            host_name: "h".into(),
            profile: None,
            started_at: 1_000,
            ended_at: None,
            status: SessionStatus::Recording,
            media_path: "/tmp/a.mp4".into(),
            index_path: "/tmp/a.idx".into(),
            total_bytes: 0,
            segment_count: 0,
            missing_seqs: 0,
            gap_count: 0,
            artifact_id: None,
            merged_into: None,
            split_reason: None,
        };
        assert_eq!(s.duration_ms(4_000), 3_000);
        s.ended_at = Some(2_500);
        assert_eq!(s.duration_ms(9_999), 1_500);
        // 时钟回拨不该产出负时长
        s.ended_at = Some(500);
        assert_eq!(s.duration_ms(9_999), 0);
    }

    #[test]
    fn task_resumable_needs_pending_cursor() {
        let mut t = TaskRecord {
            id: "t1".into(),
            artifact_id: "a1".into(),
            pipeline: vec![TaskNode {
                name: "thumb".into(),
                params: serde_json::json!({}),
                status: TaskStatus::Done,
                config_fingerprint: None,
            }],
            status: TaskStatus::Pending,
            cursor: 0,
            progress: 0.0,
            error: None,
            claim: None,
            heartbeat_at: 0,
            created_at: 0,
            updated_at: 0,
        };
        assert!(t.resumable());
        t.cursor = 1;
        assert!(!t.resumable(), "游标到底就没什么可续的");
        t.cursor = 0;
        t.status = TaskStatus::Done;
        assert!(!t.resumable());
    }

    #[test]
    fn event_builder_chains() {
        let e = EventRecord::new(7, 100, "warn", "session.stalled", "卡住了")
            .with_room("room1")
            .with_session(9)
            .with_detail("stall_ms", "45000");
        assert_eq!(e.seq, 7);
        assert_eq!(e.room_id.as_deref(), Some("room1"));
        assert_eq!(e.session_id, Some(9));
        assert_eq!(e.detail.get("stall_ms").map(String::as_str), Some("45000"));
    }
}
