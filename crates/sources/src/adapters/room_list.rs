//! 在线房间列表的通用条目（跨平台）。
//!
//! 适配器只负责把各自上游的房间列表归一成 [`RoomSummary`]，HTTP 层与前端
//! 只认这一种形状；新增一个「有列表接口」的平台不需要再复制一套响应结构。
//!
//! 是否有在线列表能力统一由能力矩阵 `capabilities.room_list` 声明（唯一真相），
//! 不在本模块另维护平台名单。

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
    /// 是否分级（成人）房间，前端据此在封面右上角打 19+ 角标。
    ///
    /// 对齐 pandatv APK：列表项 `isAdult=true` 或 `category="adt"` 即置真
    /// （成人认证账号下这类房间才会进榜）。其他平台的列表接口没有等价字段，
    /// 一律填 `false`，不按「站点性质」猜。
    pub adult: bool,
    /// 是否服务端**置顶推广位**（pandatv 列表项 `promotionYN="Y"`）。
    ///
    /// 这类房间被服务端强制排在头部，观看人数可能远低于后面的房间；不标记
    /// 的话前端「观看量排序」看起来像排错了。其他平台一律 `false`。
    pub promoted: bool,
}
