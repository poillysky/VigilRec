//! 在线房间列表的通用条目（跨平台）。
//!
//! 适配器只负责把各自上游的房间列表归一成 [`RoomSummary`]，HTTP 层与前端
//! 只认这一种形状；新增一个「有列表接口」的平台不需要再复制一套响应结构。
//!
//! 没有列表接口的平台（如 fc2 / 长尾站点）不实现 `list_rooms`，
//! 由 `supports_room_list` 显式声明，HTTP 层据此返回明确错误而不是空列表。

/// 一条在线房间摘要。
#[derive(Debug, Clone, serde::Serialize)]
pub struct RoomSummary {
    /// 平台内的稳定 id（主播名 / 房间号），前端用作选择键。
    pub id: String,
    /// 展示名（主播名）。
    pub name: String,
    /// 房间标题。
    pub title: String,
    /// 封面原图 URL（可为空）。
    pub cover: Option<String>,
    /// 用于建房间的规范 URL。
    pub url: String,
    /// 当前人气（没有该字段的平台填 0）。
    pub viewers: u64,
    /// 平台原始状态串（`public` / `private` / …）。
    ///
    /// 这是**可录性**，不是在线与否：私秀（`private`）的主播依然在线。
    pub status: String,
    /// 主播是否在线。
    ///
    /// 列表接口本身就只返回在线房间，所以恒为 `true`；显式给出是为了让前端
    /// 不必拿 `status == "public"` 猜在线（那会把私秀误标成离线）。
    pub online: bool,
}

/// 该平台是否提供在线房间列表接口。
///
/// 只列**已有参考实现并落到代码**的平台：Chaturbate（联盟 onlinerooms）、
/// Cam4（directoryCams）、CamSoda（browse/react）、Amateur.tv（filteredcams）、
/// Pandatv（`/v1/live`，原 WinkTV）。
pub fn supports_room_list(platform: &str) -> bool {
    matches!(
        platform,
        "chaturbate" | "cam4" | "camsoda" | "amateurtv" | "pandatv"
    )
}
