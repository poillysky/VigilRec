//! 房间过程状态（录制编排阶段）的可序列化快照。
//!
//! # 为什么要有这个枚举
//!
//! 运行态里的 `state` 以前是裸 `String`：写侧 `set_state(room_id, "Recording")`、
//! 读侧 `state == "Recording"`，全部靠记忆对齐。拼错一个字母编译器不管，表现为
//! 「前端永远显示不录」这类静默故障（曾经 `diagnose` 里 `state == "recording"`
//! 就因大小写对不上而恒为假）。
//!
//! # 字符串口径**逐字不变**
//!
//! 对外（`/api/rooms`、SSE `rooms` 帧、前端 `runtime.state === 'Recording'`）
//! 仍然序列化成原字符串：首字母大写的 `Idle`/`Probing`/`Resolving`/`Starting`/
//! `Recording`/`Finalizing`/`Backoff`/`Paused`。枚举化只影响 Rust 侧的类型，
//! 不动 JSON 形状。
//!
//! # 与相邻类型的分工（别混用）
//!
//! - `capture_core::actor::RoomPhase`：typestate 状态机的运行时快照，`as_str()`
//!   走**全小写**口径（日志/指标标签用），本类型的字符串是**首字母大写**。
//!   两者语义一一对应，但字符串口径不同，不能互相替换。
//! - `observe::room_state::RoomState`：Prometheus 的数值编码（`0..=7`），由
//!   [`RoomPhase::as_str`] 经大小写不敏感解析还原（见 `observe::api::state_of`）。

use serde::{Deserialize, Deserializer, Serialize};

/// 房间过程状态（录制编排阶段）。
///
/// `Default` 是 [`RoomPhase::Idle`]：进程刚起、房间还没被探测过时，对外应该
/// 显示「空闲/等待开播」，而不是空串或「录制中」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum RoomPhase {
    /// 定时探测中（未开播）。
    #[default]
    Idle,
    /// 正在探测开播状态。
    Probing,
    /// 开播且可解析，正在取 StreamPlan。
    Resolving,
    /// 拿到 plan，试连接/试读首个分片。
    Starting,
    /// 正在录制。
    Recording,
    /// 收尾（封口/转移/校验）。
    Finalizing,
    /// 失败退避（房间级）。
    Backoff,
    /// 进程级停摆（磁盘低水位/全局暂停）。
    Paused,
}

impl RoomPhase {
    /// 全部取值（顺序与 `observe::RoomState` 的数值编码一致）。
    pub const ALL: [Self; 8] = [
        Self::Idle,
        Self::Probing,
        Self::Resolving,
        Self::Starting,
        Self::Recording,
        Self::Finalizing,
        Self::Backoff,
        Self::Paused,
    ];

    /// 对外字符串（与旧实现的字面量逐字一致，首字母大写）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Probing => "Probing",
            Self::Resolving => "Resolving",
            Self::Starting => "Starting",
            Self::Recording => "Recording",
            Self::Finalizing => "Finalizing",
            Self::Backoff => "Backoff",
            Self::Paused => "Paused",
        }
    }

    /// 从字符串解析（大小写不敏感，首尾空白忽略）。
    ///
    /// 给旧数据/外部输入兜底用：未知值返回 `None`，由调用方决定策略——
    /// 反序列化统一落 [`RoomPhase::Idle`] 并告警，绝不 panic。
    pub fn parse(raw: &str) -> Option<Self> {
        let t = raw.trim().to_ascii_lowercase();
        Some(match t.as_str() {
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

    /// 事件键后缀（`room.<小写状态>`，与旧实现 `room.recording` 等价）。
    pub fn event_suffix(self) -> &'static str {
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
}

impl std::fmt::Display for RoomPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 反序列化：认大小写，**未知串落 `Idle` 而不是报错**。
///
/// 运行态是派生数据，读侧必须容错：旧版本写下的、未来版本新增的状态，
/// 都不该让一整份快照（乃至整个请求）解析失败。这里不用 `#[serde(other)]`——
/// 它对带自定义形态的枚举不可用（那是 internally tagged 的语法）。
impl<'de> Deserialize<'de> for RoomPhase {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = <String as Deserialize>::deserialize(deserializer)?;
        Ok(Self::parse(&raw).unwrap_or_else(|| {
            tracing::warn!(
                state = %raw,
                "未知房间状态，按 Idle 处理（旧数据/降级回滚都不该 panic）"
            );
            Self::Idle
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 字符串口径是**对外契约**：必须与改造前的字面量逐字一致。
    #[test]
    fn as_str_matches_legacy_literals() {
        assert_eq!(RoomPhase::Idle.as_str(), "Idle");
        assert_eq!(RoomPhase::Probing.as_str(), "Probing");
        assert_eq!(RoomPhase::Resolving.as_str(), "Resolving");
        assert_eq!(RoomPhase::Starting.as_str(), "Starting");
        assert_eq!(RoomPhase::Recording.as_str(), "Recording");
        assert_eq!(RoomPhase::Finalizing.as_str(), "Finalizing");
        assert_eq!(RoomPhase::Backoff.as_str(), "Backoff");
        assert_eq!(RoomPhase::Paused.as_str(), "Paused");
        assert_eq!(RoomPhase::ALL.len(), 8);
    }

    #[test]
    fn default_is_idle() {
        assert_eq!(RoomPhase::default(), RoomPhase::Idle);
        assert_eq!(RoomPhase::default().to_string(), "Idle");
    }

    #[test]
    fn parse_round_trips_and_is_case_insensitive() {
        for p in RoomPhase::ALL {
            assert_eq!(RoomPhase::parse(p.as_str()), Some(p));
            assert_eq!(RoomPhase::parse(&p.as_str().to_ascii_lowercase()), Some(p));
        }
        assert_eq!(
            RoomPhase::parse("  RECORDING \n"),
            Some(RoomPhase::Recording)
        );
    }

    #[test]
    fn parse_rejects_unknown_strings() {
        assert_eq!(RoomPhase::parse(""), None);
        assert_eq!(RoomPhase::parse("stopped"), None);
        assert_eq!(RoomPhase::parse("RecordingX"), None);
    }

    /// 序列化必须是 `"Recording"` 这种裸字符串，不是 `{"Recording":{}}`。
    #[test]
    fn serializes_to_legacy_string() {
        for p in RoomPhase::ALL {
            let json = serde_json::to_string(&p).unwrap_or_default();
            assert_eq!(json, format!("\"{}\"", p.as_str()));
        }
    }

    /// 反序列化容错：旧数据/降级回滚遇到未知串落 `Idle`，不 panic。
    #[test]
    fn unknown_string_deserializes_to_idle() {
        let p: RoomPhase = serde_json::from_str("\"Recording\"").unwrap_or_default();
        assert_eq!(p, RoomPhase::Recording);
        let p: RoomPhase = serde_json::from_str("\"recording\"").unwrap_or_default();
        assert_eq!(p, RoomPhase::Recording, "小写旧值也要认");
        let p: RoomPhase = serde_json::from_str("\"stopped\"").unwrap_or_default();
        assert_eq!(p, RoomPhase::Idle, "未知值必须兜底成 Idle");
    }

    #[test]
    fn event_suffix_is_lowercase_legacy_key() {
        assert_eq!(RoomPhase::Recording.event_suffix(), "recording");
        assert_eq!(RoomPhase::Backoff.event_suffix(), "backoff");
        for p in RoomPhase::ALL {
            assert_eq!(p.event_suffix(), p.as_str().to_ascii_lowercase());
        }
    }
}
