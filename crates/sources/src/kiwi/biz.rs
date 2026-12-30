//! 通用业务调试入口：任意 path + 任意 protobuf body 打一次多彩 `/go/ws/chat`。
//!
//! 对齐 Python 侧 `pure_biz.py`：复用 [`super::duocai_room::DuoCaiRoomClient`] 的
//! 引导 / `login/init` / 请求解码链路，但 path、body、入口节点全部由调用方给定，
//! 用于逆向下一个新接口（列表、详情、token 之外的服务）。
//!
//! ```text
//! route_id 默认 0x1a8（kiwi_go）；指定 host 时跳过节点池直接用该地址。
//! 返回「内层业务字节」（已剥 KCP/WS/protobuf 包装），业务错误转成 Err。
//! ```

use std::time::Duration;

use super::duocai_login::DuocaiIdentity;
use super::duocai_room::DuoCaiRoomClient;
use super::KiwiError;

/// 默认超时（与适配器一致）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);

/// 打一次任意业务接口，返回解码后的内层字节。
///
/// - `path`：如 `/room/list`、`/room/get_info_by_ids`
/// - `body`：protobuf 明文（调用方自行拼）
/// - `route_id`：服务路由 id，`None` 用 9648 默认的 `kiwi_go`(0x1a8)
/// - `addr`：强制入口 `(ip, port)`，`None` 走节点池动态节点
/// - `method`：1=GET、2=POST、3=PUT（`/room/list` 是 PUT，`/config/get_server_time` 是 GET）
pub fn raw_biz_call(
    identity: &DuocaiIdentity,
    path: &str,
    body: &[u8],
    route_id: Option<u32>,
    addr: Option<(String, u16)>,
    method: i32,
    timeout: Duration,
) -> Result<Vec<u8>, KiwiError> {
    if path.trim().is_empty() {
        return Err(KiwiError::msg("biz path 为空"));
    }
    let timeout = if timeout.is_zero() {
        DEFAULT_TIMEOUT
    } else {
        timeout
    };
    let method = if method == 0 { 3 } else { method };
    let mut client = DuoCaiRoomClient::open_at(identity, timeout, addr, route_id)?;
    client.raw_call(path, body, method)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_path() {
        let id = DuocaiIdentity {
            jwt: "j".into(),
            apns: "a".into(),
            user_id: "1".into(),
            biz_token: String::new(),
            kind: "guest".into(),
            device_uuid: String::new(),
            mobile: String::new(),
        };
        assert!(raw_biz_call(&id, "  ", b"", None, None, 3, Duration::from_secs(1)).is_err());
    }
}
