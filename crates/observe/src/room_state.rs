//! 房间状态编码（`21-可观测性与Grafana` §2.2）。
//!
//! # 为什么用数字
//!
//! `vigilrec_room_state` 是 gauge：Prometheus 的 gauge 只能存数值，状态名进
//! `platform` 那样的 label 会让 `max()`/`sum()` 这类聚合失去意义。所以状态编
//! 成 0..=7，语义由本模块唯一持有。
//!
//! # 编码是契约
//!
//! 编码值会被写进 Grafana 面板的查询（`state == 4` 表示正在录制）与告警规则
//! （`21§4.2` 的 `RoomStuckRecording`）。**新增状态必须追加到末尾**，中间插一
//! 个会让所有历史面板在升级后静默错位——面板不会报错，只会显示错的房间。
//! 与 `capture::actor::RoomPhase` 的字符串口径一一对应，由
//! [`RoomState::from_phase_str`] 守着。

use serde::{Deserialize, Serialize};

/// 房间状态（数值编码见 `21§2.2`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomState {
    /// 0：定时探测中（未开播）。
    Idle,
    /// 1：正在探测开播状态。
    Probing,
    /// 2：开播且可解析，正在取 StreamPlan。
    Resolving,
    /// 3：拿到 plan，试连接/试读首个分片。
    Starting,
    /// 4：正在录制。
    Recording,
    /// 5：收尾（封口/转移/校验）。
    Finalizing,
    /// 6：失败退避。
    Backoff,
    /// 7：进程级停摆（磁盘低水位/全局暂停）。
    Paused,
}

impl RoomState {
    /// 数值编码（写进 gauge）。
    pub fn code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Probing => 1,
            Self::Resolving => 2,
            Self::Starting => 3,
            Self::Recording => 4,
            Self::Finalizing => 5,
            Self::Backoff => 6,
            Self::Paused => 7,
        }
    }

    /// 字符串名（与 `capture::actor::RoomPhase::as_str` 同口径）。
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

    /// 中文短名（前端与告警文案用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "空闲",
            Self::Probing => "探测中",
            Self::Resolving => "解析中",
            Self::Starting => "启动中",
            Self::Recording => "录制中",
            Self::Finalizing => "收尾中",
            Self::Backoff => "退避中",
            Self::Paused => "已暂停",
        }
    }

    /// 全部状态（按编码升序）。
    pub fn all() -> [Self; 8] {
        [
            Self::Idle,
            Self::Probing,
            Self::Resolving,
            Self::Starting,
            Self::Recording,
            Self::Finalizing,
            Self::Backoff,
            Self::Paused,
        ]
    }

    /// 从字符串解析（大小写不敏感，认 `failed` 这个历史别名）。
    ///
    /// `failed` 映射到 `Backoff`：早期版本把「连续失败」直接叫 `failed`，
    /// 而 21§2.2 的编码表里没有第 8 个值。映射到 `Backoff` 是唯一不新增编码
    /// 又保留可见性的做法——两者在面板上的处置方式相同（都说明房间在等）。
    pub fn from_phase_str(s: &str) -> Option<Self> {
        let t = s.trim().to_ascii_lowercase();
        Some(match t.as_str() {
            "idle" => Self::Idle,
            "probing" => Self::Probing,
            "resolving" => Self::Resolving,
            "starting" => Self::Starting,
            "recording" => Self::Recording,
            "finalizing" => Self::Finalizing,
            "backoff" | "failed" => Self::Backoff,
            "paused" => Self::Paused,
            _ => return None,
        })
    }

    /// 从编码反解（越界返 None）。
    pub fn from_code(code: u8) -> Option<Self> {
        Self::all().into_iter().find(|s| s.code() == code)
    }

    /// 是否占用并发额度（与 `RoomPhase::holds_slot` 同口径）。
    ///
    /// `/api/stats` 的 `rooms.recording` 只数 `Recording`；这里单列
    /// `holds_slot` 是给「实际占着资源但还没开始录」的统计用。
    pub fn holds_slot(self) -> bool {
        matches!(
            self,
            Self::Resolving | Self::Starting | Self::Recording | Self::Finalizing
        )
    }

    /// 是否算「活跃」（非空闲、非退避、非暂停）。
    pub fn is_active(self) -> bool {
        self.holds_slot()
    }
}

impl std::fmt::Display for RoomState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 编码值必须与 `21§2.2` 表逐行一致——它是 Grafana 面板与告警规则的契约。
    #[test]
    fn codes_match_documented_table() {
        assert_eq!(RoomState::Idle.code(), 0);
        assert_eq!(RoomState::Probing.code(), 1);
        assert_eq!(RoomState::Resolving.code(), 2);
        assert_eq!(RoomState::Starting.code(), 3);
        assert_eq!(RoomState::Recording.code(), 4);
        assert_eq!(RoomState::Finalizing.code(), 5);
        assert_eq!(RoomState::Backoff.code(), 6);
        assert_eq!(RoomState::Paused.code(), 7);
    }

    /// 字符串口径必须与 `capture::actor::RoomPhase::as_str` 完全一致。
    #[test]
    fn phase_strings_match_capture_crate() {
        assert_eq!(RoomState::Idle.as_str(), "idle");
        assert_eq!(RoomState::Probing.as_str(), "probing");
        assert_eq!(RoomState::Resolving.as_str(), "resolving");
        assert_eq!(RoomState::Starting.as_str(), "starting");
        assert_eq!(RoomState::Recording.as_str(), "recording");
        assert_eq!(RoomState::Finalizing.as_str(), "finalizing");
        assert_eq!(RoomState::Backoff.as_str(), "backoff");
        assert_eq!(RoomState::Paused.as_str(), "paused");
    }

    #[test]
    fn all_is_sorted_by_code() {
        let codes: Vec<u8> = RoomState::all().iter().map(|s| s.code()).collect();
        assert_eq!(codes, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn roundtrip_code_and_string() {
        for s in RoomState::all() {
            assert_eq!(RoomState::from_code(s.code()), Some(s));
            assert_eq!(RoomState::from_phase_str(s.as_str()), Some(s));
        }
    }

    /// 编码表里没有 `failed`，历史别名要落到 `Backoff`，不能悄悄变 Idle。
    #[test]
    fn legacy_failed_maps_to_backoff() {
        assert_eq!(
            RoomState::from_phase_str("failed"),
            Some(RoomState::Backoff)
        );
        assert_eq!(
            RoomState::from_phase_str("FAILED"),
            Some(RoomState::Backoff)
        );
    }

    #[test]
    fn unknown_strings_are_rejected() {
        assert_eq!(RoomState::from_phase_str("stopped"), None);
        assert_eq!(RoomState::from_phase_str(""), None);
        assert_eq!(RoomState::from_code(8), None);
    }

    #[test]
    fn only_in_flight_states_hold_a_slot() {
        let holding: Vec<u8> = RoomState::all()
            .iter()
            .filter(|s| s.holds_slot())
            .map(|s| s.code())
            .collect();
        // Resolving/Starting/Recording/Finalizing
        assert_eq!(holding, vec![2, 3, 4, 5]);
    }

    #[test]
    fn every_state_has_a_chinese_label() {
        for s in RoomState::all() {
            assert!(!s.label().is_empty());
            assert!(s.label().chars().count() <= 4, "{} 标签过长", s.as_str());
        }
    }
}
