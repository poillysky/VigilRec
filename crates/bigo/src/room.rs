//! 房间模式。
//!
//! 对齐参考 `rooms.go`：只有 `flags` 同时带「多嘉宾(1<<2)」与「语音(1<<4)」
//! 才是语音多嘉宾；只带多嘉宾是**视频多嘉宾**（混合），否则按普通单流处理。
//! 缺视频/缺网页播放地址本身**不能**推出语音房——旧版本响应没有 `flags`
//! 时必须回落到普通路径。

use crate::pjoin::PJoinChannelRes;

/// 房间模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RoomKind {
    /// 普通单流房（未带多嘉宾标记，或响应缺少 flags 字段）。
    #[default]
    Unknown,
    /// 语音多嘉宾：每条音轨来自不同嘉宾，必须走原生分轨，不能拿网页混流顶替。
    AudioMultiGuest,
    /// 视频多嘉宾：原生 video 代理列表是嘉宾画面，按原生订阅处理。
    HybridMultiGuest,
}

impl RoomKind {
    /// 是否多嘉宾房（原生订阅路径）。
    pub fn is_multi_guest(self) -> bool {
        matches!(self, Self::AudioMultiGuest | Self::HybridMultiGuest)
    }
}

impl PJoinChannelRes {
    /// 从 `flags` 判定房间模式。
    pub fn room_kind(&self) -> RoomKind {
        const MULTI_GUEST: u32 = 1 << 2;
        const VOICE: u32 = 1 << 4;
        if self.flags & (MULTI_GUEST | VOICE) == (MULTI_GUEST | VOICE) {
            return RoomKind::AudioMultiGuest;
        }
        if self.flags & MULTI_GUEST != 0 {
            return RoomKind::HybridMultiGuest;
        }
        RoomKind::Unknown
    }
}
