//! duocai 适配器（多彩直播）—— **独立平台**。
//!
//! 多彩（duocai）与鲍鱼 pid=449「半糖直播」是同一后端、同一 libkiwi SDK、同一
//! Agora AppId（`84437b2ceb75422ab1f7df9c2689241d`），但本适配器遵循「多彩是
//! 独立项目」的定位：
//!
//! - **房间列表 / 房间 detail（real_room_id）**：借鲍鱼聚合网关（游客身份，绝不
//!   用会员号）——这是唯一允许借鲍鱼的部分。
//! - **登录 / JWT / Agora token 签发**：全部走多彩自己的 9875（`duocai_guest_login`
//!   + 多彩身份自签 007e），**不碰鲍鱼 identity_file / 会员账号**。
//! - **收流**：标准 Agora WebRTC（`StreamPlan::WebRtc`），与平台无关。
//!
//! URL 约定：`duocai://{plat_id}/{room_id}` 或 `duocai://{room_id}`（默认 449）。

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, WebRtcPlan};

use super::baoyu::Baoyu;
use super::duocai_agora;

/// 多彩默认子平台 = 449 半糖（与鲍鱼半糖同一后端）。
pub const DUOCAI_DEFAULT_PLAT: i64 = 449;

/// duocai 适配器。
pub struct DuoCai;

/// 把多彩 URL（`duocai://[plat/]room`）归一成鲍鱼 URL（`baoyu://plat/room`），
/// 用于「借鲍鱼网关取房间 detail」这一段。
pub fn to_baoyu_url(url: &str) -> Result<String, SourceError> {
    let s = url.trim();
    if let Some(rest) = s.strip_prefix("baoyu://") {
        return Ok(format!("baoyu://{rest}"));
    }
    // 允许裸串：`duocai://...` 前缀可省（新建房间经 normalize 后常存成 `449/561`
    // 或纯 `561`）。
    let rest = match s.strip_prefix("duocai://") {
        Some(r) => r,
        None => s.strip_prefix("baoyu://").unwrap_or(s),
    };
    let rest = rest.trim_matches('/');
    if rest.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "duocai URL 缺少房间号: {url}"
        )));
    }
    let parts: Vec<&str> = rest.splitn(2, '/').collect();
    match parts.as_slice() {
        [plat, room] if !plat.is_empty() && !room.is_empty() => {
            if plat.parse::<i64>().is_err() {
                return Err(SourceError::Unsupported("duocai 子平台 ID 非数字".into()));
            }
            Ok(format!("baoyu://{plat}/{room}"))
        }
        [room] if !room.is_empty() => Ok(format!("baoyu://{DUOCAI_DEFAULT_PLAT}/{room}")),
        _ => Err(SourceError::Unsupported(format!(
            "duocai URL 需 duocai://[plat/]room: {url}"
        ))),
    }
}

/// 复制成鲍鱼上下文（`platform` 切 `baoyu`，其余共享）。仅用于「借鲍鱼网关取
/// 房间列表/详情」这一段。
///
/// **关键**：清空 username/password，强制鲍鱼 token 走游客路径——多彩只在房间
/// 列表这一环借鲍鱼，且绝不用会员号。
fn as_baoyu_guest_ctx(ctx: &AdapterCtx) -> AdapterCtx {
    // cfg 是 Arc<Config>：克隆一份、清空 baoyu 凭据后重新包 Arc，
    // 这样 baoyu_token 闭包内 `user/pass` 为空 → 自动走 guest_login（游客）。
    let mut cfg = (*ctx.cfg).clone();
    if let Some(pc) = cfg.platforms_cfg.get_mut("baoyu") {
        pc.username = String::new();
        pc.password = String::new();
    }
    AdapterCtx {
        http: ctx.http.clone(),
        cfg: std::sync::Arc::new(cfg),
        platform: "baoyu".to_string(),
        cdn: ctx.cdn.clone(),
        profile: ctx.profile.clone(),
        endpoints: ctx.endpoints.clone(),
    }
}

impl DuoCai {
    /// 子平台列表（借鲍鱼网关，游客）。
    pub async fn sub_platforms(
        ctx: &AdapterCtx,
    ) -> Result<Vec<super::baoyu::BaoyuSubPlatform>, SourceError> {
        let bctx = as_baoyu_guest_ctx(ctx);
        Baoyu::sub_platforms(&bctx).await
    }

    /// 某子平台房间列表（借鲍鱼网关，游客）。
    pub async fn sub_rooms(
        ctx: &AdapterCtx,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<super::baoyu::BaoyuRoom>, SourceError> {
        let bctx = as_baoyu_guest_ctx(ctx);
        Baoyu::sub_rooms(&bctx, plat_id, keyword).await
    }

    /// 多彩自己的游客登录（9875），刷新并缓存多彩身份。返回成功与否。
    pub async fn login_now(_ctx: &AdapterCtx) -> Result<bool, SourceError> {
        let timeout = std::time::Duration::from_secs(12);
        tokio::task::spawn_blocking(move || duocai_agora::ensure_login(timeout))
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩登录任务失败: {e}")))?
            .map(|_| true)
    }

    /// 多彩游客登录（与 login_now 同义；多彩无会员概念，统一走游客自签身份）。
    pub async fn guest_login_now(ctx: &AdapterCtx) -> Result<bool, SourceError> {
        Self::login_now(ctx).await
    }

    /// 多彩登录态快照：根据本地是否缓存了有效多彩身份。
    pub async fn token_state(ctx: &AdapterCtx) -> Result<super::baoyu::TokenState, SourceError> {
        let _ = ctx;
        let (ok, exp) = duocai_agora::identity_state();
        Ok(super::baoyu::TokenState {
            member: false,
            guest: ok,
            active: if ok { "guest" } else { "none" },
            expires_at_ms: exp,
        })
    }
}

#[async_trait]
impl SourceAdapter for DuoCai {
    fn name(&self) -> &'static str {
        "duocai"
    }

    fn matches(&self, url: &str) -> bool {
        url.trim().starts_with("duocai://")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        // 探活/房间详情借鲍鱼网关（游客）——属于「房间列表」范畴。
        // 走 Baoyu.probe 拿到完整 Probe（含 room detail 判活结果），再**把本次
        // detail 里解析出的 real_room_id 写进 opaque**，让 resolve 直接复用，
        // 省掉进房时对鲍鱼网关的第二次 `room/detail` 往返（多彩进房加速）。
        let bctx = as_baoyu_guest_ctx(ctx);
        let burl = to_baoyu_url(room.url)?;
        let bref = RoomRef {
            platform: "baoyu",
            url: &burl,
            name: room.name,
        };
        let mut p = Baoyu.probe(&bctx, &bref).await?;
        // 复用 probe 阶段的 {plat,rid}，并在直播时补取一次 real_room_id 写入 opaque。
        // （只在 live 时补取；离线房没必要再打 detail。即便如此这也只是把 resolve
        //  的那次 detail 前移到 probe，resolve 不再重复请求。）
        if p.live() {
            if let Some(ProbeData(val)) = p.opaque.as_ref() {
                let plat = val
                    .get("plat")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(DUOCAI_DEFAULT_PLAT);
                let rid = val
                    .get("rid")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !rid.is_empty() {
                    if let Ok(data) = super::baoyu::room_detail_pub(&bctx, plat, &rid).await {
                        let channel = super::baoyu::real_room_id_of(&data);
                        if !channel.is_empty() {
                            p.opaque = Some(ProbeData(serde_json::json!({
                                "plat": plat,
                                "rid": rid,
                                "channel": channel,
                            })));
                        }
                    }
                }
            }
        }
        Ok(p)
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        // opaque 里 probe 阶段已带真实 Agora channel（real_room_id）。命中就用，
        // 未带（离线/探活未补取）才回退到借鲍鱼网关补取一次。
        let was_live = probe.live();
        let d = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("duocai probe 缺少 opaque".into()))?;
        let plat =
            d.0.get("plat")
                .and_then(|v| v.as_i64())
                .unwrap_or(DUOCAI_DEFAULT_PLAT);
        let rid =
            d.0.get("rid")
                .and_then(|v| v.as_str())
                .ok_or_else(|| SourceError::Upstream("duocai probe 缺少 rid".into()))?
                .to_string();

        let mut channel =
            d.0.get("channel")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

        // probe 没带 channel（未直播补取 / 旧 opaque）：回退借鲍鱼网关游客取一次。
        if channel.is_empty() {
            let bctx = as_baoyu_guest_ctx(ctx);
            let data = super::baoyu::room_detail_pub(&bctx, plat, &rid).await?;
            channel = super::baoyu::real_room_id_of(&data);
        }
        if channel.is_empty() {
            return Err(if was_live {
                SourceError::Upstream("多彩房间无 real_room_id（可能未开播/付费房）".into())
            } else {
                SourceError::Offline
            });
        }

        // 多彩自己签 007e token（不借鲍鱼 identity；命中 token 缓存则跳过握手）。
        let ch = channel.clone();
        let cred = tokio::task::spawn_blocking(move || duocai_agora::sign_duocai_agora(&ch, ""))
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩 Agora 签发任务失败: {e}")))??;

        // uid 可能不是纯数字（UUID 等）：非数字时走字符串身份，不能静默塞 0。
        // 与通用 Agora URL 解析（agora.rs:52-54）保持同一判据。
        let uid_str = cred.uid.trim().to_string();
        let parsed_uid = uid_str.parse::<u64>().ok();
        let string_uid = !uid_str.is_empty() && parsed_uid.is_none();
        if string_uid {
            tracing::warn!(
                channel = %cred.channel,
                "多彩 Agora uid 非数字，按字符串身份进房"
            );
        }
        Ok(StreamPlan::WebRtc(WebRtcPlan {
            app_id: cred.app_id,
            channel: cred.channel,
            token: cred.token,
            uid: parsed_uid.unwrap_or(0),
            uid_str,
            string_uid,
            proxy: ProxyLeg::Api,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn matches_duocai_scheme() {
        assert!(DuoCai.matches("duocai://449/123"));
        assert!(DuoCai.matches("duocai://877109"));
        assert!(!DuoCai.matches("baoyu://449/123"));
    }

    #[test]
    fn to_baoyu_url_with_plat() {
        assert_eq!(
            to_baoyu_url("duocai://449/19778547").unwrap(),
            "baoyu://449/19778547"
        );
    }

    #[test]
    fn to_baoyu_url_defaults_plat() {
        assert_eq!(
            to_baoyu_url("duocai://19778547").unwrap(),
            format!("baoyu://{DUOCAI_DEFAULT_PLAT}/19778547")
        );
    }

    #[test]
    fn to_baoyu_url_passthrough_baoyu() {
        assert_eq!(to_baoyu_url("baoyu://449/x").unwrap(), "baoyu://449/x");
    }

    #[test]
    fn to_baoyu_url_rejects_garbage() {
        assert!(to_baoyu_url("http://x/y").is_err());
        assert!(to_baoyu_url("duocai://").is_err());
        assert!(to_baoyu_url("duocai://abc/123").is_err());
    }

    #[test]
    fn name_is_duocai() {
        assert_eq!(<DuoCai as SourceAdapter>::name(&DuoCai), "duocai");
    }
}
