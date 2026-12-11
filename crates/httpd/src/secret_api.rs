//! 按需读取单个凭据明文（前端「眼睛」按钮）。
//!
//! 一个端点：
//!
//! - `POST /api/secret`：`{field}` → `{field, value}`。
//!
//! # 为什么要有这个端点
//!
//! `GET /api/config` 吐的是 `Config::masked()`，所有凭据一律 `***`
//! （`docs/1-架构/04-数据模型与API契约.md` §1 第 5 条）。这在「只读一遍配置」
//! 的场景下没问题，但**用户没法核对已保存的密码**：密码框显示 `***`，眼睛
//! 按钮点开还是空——因为前端手里从来没有过真实值。
//!
//! 替代方案是「要改就重填」，但那要求用户记得密码。鲍鱼这类会员平台一旦
//! 填错就是登录失败，而失败提示只会说「账号或密码错误」，排查时无法区分
//! 「密码填错」与「平台风控」。
//!
//! # 掩码红线怎么守
//!
//! 三条约束，全部是**白名单**式的：
//!
//! 1. **只有列在 [`READABLE`] 里的字段能读**。不是「排除敏感字段」，而是
//!    「枚举允许字段」——新增一个凭据字段时，默认读不到，得显式加进来。
//! 2. **走受保护路由**（`build_router` 的 protected 段）。开了鉴权就必须先
//!    登录，与 `/api/config` 同级；没开鉴权的单机部署本来整份 config.yml
//!    就在同一个人手里，多这一层不降低实际暴露面。
//! 3. **不进日志、不进事件流**。handler 里没有任何 `tracing` 调用，响应体
//!    也不经过 `masked()`——它本身就是一次显式的、单字段的、用户主动触发的
//!    读取，不是批量导出。
//!
//! 反过来，「`/api/config` 永远吐掩码」这条不变：批量导出仍然是掩码，只有
//! 用户点某一只眼睛时才读那一个字段。

use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

/// 允许按需读取的字段白名单。
///
/// 每一条都是「用户自己填进去、事后需要核对」的凭据。不在这里的字段一律
/// 403，包括 `mtproto.api_hash`（Telegram 应用级凭据，与本项目的用户账号
/// 无关）与 `alert.webhook`（写进告警渠道就行，不需要回读）。
const READABLE: &[&str] = &[
    // 平台账号密码（鲍鱼会员等）
    "platforms_cfg.{id}.password",
    // 平台 Cookie（抖音 ttwid、Stripchat 会话）
    "platforms_cfg.{id}.cookie",
    // MOUFLON 同步 Token
    "mouflon.auth_token",
    // 分腿代理认证。四条腿逐个列出来而不是写 `{leg}`：占位段接受任意名字，
    // 用 `{leg}` 等于允许 `net.proxy_auth.<任意>.password`，将来 `ProxyAuthConfig`
    // 里多一个非代理字段就会被这个通配吞进来。
    "net.proxy_auth.api.username",
    "net.proxy_auth.api.password",
    "net.proxy_auth.cdn.username",
    "net.proxy_auth.cdn.password",
    "net.proxy_auth.browse.username",
    "net.proxy_auth.browse.password",
    "net.proxy_auth.upload.username",
    "net.proxy_auth.upload.password",
];

/// 请求体。
#[derive(Debug, Deserialize)]
pub struct SecretRequest {
    /// 字段路径，如 `platforms_cfg.baoyu.password`。
    pub field: String,
}

/// 响应体。
#[derive(Debug, Serialize)]
pub struct SecretReply {
    /// 回显请求的字段路径，前端用它确认响应没串。
    pub field: String,
    /// 明文。字段存在但值为空时是空串（不是 `null`）——前端据此区分
    /// 「没配」与「读取失败」。
    pub value: String,
}

/// 注册路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/secret", post(read_secret))
}

/// 读单个字段的明文。
async fn read_secret(
    State(st): State<Arc<AppState>>,
    Json(req): Json<SecretRequest>,
) -> ApiResult<Json<SecretReply>> {
    let field = req.field.trim().to_string();
    if field.is_empty() {
        return Err(ApiError::bad_request("bad_request", "field 不能为空"));
    }
    if !allowed(&field) {
        return Err(ApiError::forbidden(
            codes::SECRET_NOT_READABLE,
            format!("字段 `{field}` 不允许读取明文；可读字段见 secret_api::READABLE"),
        ));
    }

    let cfg = st.config.store().load_full();
    let value = extract(&cfg, &field)
        .ok_or_else(|| ApiError::not_found(format!("字段 `{field}` 不存在或没有值")))?;

    Ok(Json(SecretReply { field, value }))
}

/// 路径是否命中白名单。
///
/// 白名单条目用 `{id}` 占位，逐段比对：段数必须相等，占位段接受
/// 任意非空名字，其余段必须字面相同。这样 `platforms_cfg.baoyu.password`
/// 命中，而 `platforms_cfg.baoyu.enabled` 不命中（第三段字面不符）。
fn allowed(field: &str) -> bool {
    let segs: Vec<&str> = field.split('.').collect();
    READABLE.iter().any(|pat| {
        let pats: Vec<&str> = pat.split('.').collect();
        if pats.len() != segs.len() {
            return false;
        }
        pats.iter().zip(&segs).all(|(p, s)| {
            if p.starts_with('{') {
                !s.is_empty()
            } else {
                p == s
            }
        })
    })
}

/// 从配置里取值。
///
/// 用 `match` 而不是反射/`serde_json`：白名单本来就只有五类路径，逐个写死
/// 比「序列化整份配置再按路径查」更安全——后者一旦 `masked()` 与 `Clone`
/// 之间有人加了字段，就可能把没预期的值带出去。
fn extract(cfg: &vigilrec_config::Config, field: &str) -> Option<String> {
    let segs: Vec<&str> = field.split('.').collect();
    match segs.as_slice() {
        ["platforms_cfg", id, "password"] => cfg.platforms_cfg.get(*id).map(|p| p.password.clone()),
        ["platforms_cfg", id, "cookie"] => cfg.platforms_cfg.get(*id).map(|p| p.cookie.clone()),
        ["mouflon", "auth_token"] => Some(cfg.mouflon.auth_token.clone()),
        ["net", "proxy_auth", leg, slot] => {
            let cred = match *leg {
                "api" => &cfg.net.proxy_auth.api,
                "cdn" => &cfg.net.proxy_auth.cdn,
                "browse" => &cfg.net.proxy_auth.browse,
                "upload" => &cfg.net.proxy_auth.upload,
                _ => return None,
            };
            match *slot {
                "username" => Some(cred.username.clone()),
                "password" => Some(cred.password.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_accepts_every_documented_path() {
        assert!(allowed("platforms_cfg.baoyu.password"));
        assert!(allowed("platforms_cfg.stripchat.cookie"));
        assert!(allowed("mouflon.auth_token"));
        assert!(allowed("net.proxy_auth.cdn.password"));
        assert!(allowed("net.proxy_auth.browse.username"));
        assert!(allowed("net.proxy_auth.upload.password"));
    }

    #[test]
    fn whitelist_rejects_neighbouring_fields() {
        // 同前缀但不同尾段：能读 password 不代表能读 enabled/extra
        assert!(!allowed("platforms_cfg.baoyu.enabled"));
        assert!(!allowed("platforms_cfg.baoyu.username"));
        assert!(!allowed("platforms_cfg.baoyu.extra.quality"));
        // 段数不对
        assert!(!allowed("platforms_cfg.baoyu"));
        assert!(!allowed("platforms_cfg.baoyu.password.deep"));
        // 整份导出
        assert!(!allowed(""));
        assert!(!allowed("platforms_cfg"));
        // 其它凭据不在白名单里
        assert!(!allowed("mtproto.api_hash"));
        assert!(!allowed("alert.webhook"));
        assert!(!allowed("agora.token"));
        // 代理腿名写错
        assert!(!allowed("net.proxy_auth.api2.password"));
    }

    #[test]
    fn placeholder_segments_must_be_non_empty() {
        assert!(!allowed("platforms_cfg..password"));
        assert!(!allowed("net.proxy_auth..password"));
    }

    #[test]
    fn extract_returns_configured_values() {
        let mut cfg = vigilrec_config::Config::default();
        let p = vigilrec_config::PlatformConfig {
            password: "s3cret".into(),
            cookie: "ttwid=abc".into(),
            ..Default::default()
        };
        cfg.platforms_cfg.insert("baoyu".into(), p);
        cfg.mouflon.auth_token = "worker-token".into();
        cfg.net.proxy_auth.cdn.username = "u".into();
        cfg.net.proxy_auth.cdn.password = "p".into();

        assert_eq!(
            extract(&cfg, "platforms_cfg.baoyu.password").as_deref(),
            Some("s3cret")
        );
        assert_eq!(
            extract(&cfg, "platforms_cfg.baoyu.cookie").as_deref(),
            Some("ttwid=abc")
        );
        assert_eq!(
            extract(&cfg, "mouflon.auth_token").as_deref(),
            Some("worker-token")
        );
        assert_eq!(
            extract(&cfg, "net.proxy_auth.cdn.password").as_deref(),
            Some("p")
        );
        // 不存在的平台 → None（handler 转 404）
        assert!(extract(&cfg, "platforms_cfg.nope.password").is_none());
        // 白名单外
        assert!(extract(&cfg, "platforms_cfg.baoyu.enabled").is_none());
    }

    #[test]
    fn empty_value_is_some_empty_string() {
        let cfg = vigilrec_config::Config::default();
        // 平台存在但没填密码：回空串而不是 None —— 前端要能区分
        // 「没配」与「字段不存在」
        let mut c = cfg;
        c.platforms_cfg
            .insert("douyin".into(), vigilrec_config::PlatformConfig::default());
        assert_eq!(
            extract(&c, "platforms_cfg.douyin.password").as_deref(),
            Some("")
        );
    }
}
