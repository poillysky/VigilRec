//! 房间白名单：单房间字段（`rooms[i].{enabled,important,name,profile}`）与
//! 整表替换（`rooms`）。
//!
//! 单字段与整表分开：单字段走白名单逐段匹配、可带乐观锁；整表替换是前端
//! 「房间管理」页提交整份列表，元素按 `RoomConfig` 反序列化。
//!
//! 返回 `Ok(Some(changed))` 表示命中并已写入，`Ok(None)` 表示路径不归本组。

use serde_json::Value;
use vigilrec_config::Config;

use super::{as_bool, as_str, FieldPath, UpdateError};

/// 单房间字段写入；未命中返回 `Ok(None)`。
pub(super) fn apply_room_fields(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    if path.matches(&[("rooms", true), ("enabled", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_bool(field, value)?;
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.is_enabled();
        room.enabled = Some(want);
        return Ok(Some(old != want));
    }
    if path.matches(&[("rooms", true), ("important", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_bool(field, value)?;
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.important;
        room.important = want;
        return Ok(Some(old != want));
    }
    if path.matches(&[("rooms", true), ("name", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_str(field, value)?.to_string();
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = std::mem::replace(&mut room.name, want);
        return Ok(Some(old != room.name));
    }
    if path.matches(&[("rooms", true), ("profile", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_str(field, value)?.trim().to_string();
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.profile.clone().unwrap_or_default();
        room.profile = if want.is_empty() { None } else { Some(want) };
        return Ok(Some(old != room.profile.clone().unwrap_or_default()));
    }
    Ok(None)
}

/// 房间列表整体替换（新增 / 删除房间）；未命中返回 `Ok(None)`。
pub(super) fn apply_whole_rooms(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    if path.matches(&[("rooms", false)]) {
        let parsed: Vec<vigilrec_config::RoomConfig> = serde_json::from_value(value.clone())
            .map_err(|e| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("房间列表解析失败：{e}"),
            })?;
        let old = std::mem::replace(&mut cfg.rooms, parsed);
        return Ok(Some(old != cfg.rooms));
    }
    Ok(None)
}
