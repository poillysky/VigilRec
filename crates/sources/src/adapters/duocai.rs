//! duocai 适配器（多彩直播）—— **独立平台，纯本地协议**。
//!
//! 登录走多彩 9875，房间列表/详情/token 走 9648 `/go/ws/chat`
//! （逐字段对齐参考项目 `go_ws_client.py` / `pure_agora_token.py`）。
//! 不再借鲍鱼聚合网关。
//!
//! 收流仍是标准 Agora WebRTC（`StreamPlan::WebRtc`），录制完全复用通用
//! Agora 通道，适配器只负责给出 appid/channel/token。
//!
//! URL 约定：`duocai://[menu_id/]real_room_id`，默认 `menu_id=6`（热门）。

use async_trait::async_trait;

use std::collections::{HashMap, HashSet};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::kiwi::duocai_room::{self, RoomInfo, DEFAULT_MENU, LIVE_CHANNELS};
use crate::kiwi::{DuocaiIdentity, KiwiError};
use crate::types::{LiveStatus, Probe, ProbeData, ProbeFlags, RoomRef, StreamPlan};

use super::baoyu::{Baoyu, BaoyuRoom, BaoyuSubPlatform, TokenState};
use super::duocai_agora;

const NET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// 伪子平台 id：六个真人频道合并去重（前端第一项「全部（去重）」）。
pub const MERGED_PLAT_ID: i64 = 0;

/// duocai 适配器。
pub struct DuoCai;

/// 解析 `duocai://[menu/]real_room_id`，返回 `(menu_id, real_room_id)`。
///
/// 允许裸串（`normalize_room_url` 之前调用或旧数据）：`6/123`、`123`。
pub fn parse_duocai_url(url: &str) -> Result<(i64, i64), SourceError> {
    let s = url.trim();
    let rest = s.strip_prefix("duocai://").unwrap_or(s);
    let rest = rest.trim_matches('/');
    if rest.is_empty() {
        return Err(SourceError::Unsupported(format!(
            "duocai URL 缺少房间号: {url}"
        )));
    }
    let parts: Vec<&str> = rest.splitn(2, '/').collect();
    let (menu, room) = match parts.as_slice() {
        [menu, room] => (*menu, *room),
        [room] => ("", *room),
        _ => ("", ""),
    };
    let room_id = room
        .parse::<i64>()
        .map_err(|_| SourceError::Unsupported(format!("duocai 房间号必须是数字: {url}")))?;
    if room_id <= 0 {
        return Err(SourceError::Unsupported(format!(
            "duocai 房间号非法: {url}"
        )));
    }
    let menu_id = if menu.is_empty() {
        DEFAULT_MENU
    } else {
        menu.parse::<i64>()
            .map_err(|_| SourceError::Unsupported(format!("duocai 频道 ID 非数字: {url}")))?
    };
    Ok((menu_id, room_id))
}

/// 多彩私有封面 → 本机 `/api/cover` 可识别的伪 URL。
///
/// `duocai-img://<size><f20>` 由 `cover_cache` 识别后直连 `36.158.250.17:7955`
/// 取图并解密（零 App）；完整 http(s) 封面原样返回。
fn cover_url_of(r: &RoomInfo) -> Option<String> {
    if let Some(u) = r.cover.as_deref() {
        return Some(u.to_string());
    }
    r.cover_path
        .as_deref()
        .map(|p| format!("duocai-img://256{p}"))
}

/// 第二张图（竖版封面/侧脸），详情预览用。
fn cover2_url_of(r: &RoomInfo) -> Option<String> {
    if let Some(u) = r.cover2.as_deref() {
        return Some(u.to_string());
    }
    r.cover2_path
        .as_deref()
        .map(|p| format!("duocai-img://512{p}"))
}

/// 房列表按热度（`f21/2`）降序，与 App 卡片热度榜同序。
fn sort_by_heat(rooms: &mut [RoomInfo]) {
    rooms.sort_by_key(|a| std::cmp::Reverse(a.heat));
}

fn room_to_baoyu(r: &RoomInfo) -> BaoyuRoom {
    BaoyuRoom {
        id: r.real_room_id,
        room_id: r.real_room_id,
        name: r.name.clone(),
        title: r.name.clone(),
        cover: cover_url_of(r).unwrap_or_default(),
        // 真在播 = `f28==2`（真人房型）且 `f12==2`（服务端 onAir，§40 实测）。
        // 旧注释说的「Agora 实测兜底」已不需要：缺少 f12 的房即便热度很高也未开播。
        online: r.online_hint(),
        // 界面热度 = f21 / 2（§35 实测对齐），不是原始 f21。
        viewers: r.heat as i64,
        // 鲍鱼房间类型枚举对多彩不适用：多彩房免费/付费由 paid/pay_type 表达，恒 0（免费）。
        room_type: 0,
        // 免费/付费/PK 区分（§37 实测）：f9 livePayType、f10 liveFee、f14 battleId。
        paid: r.is_paid(),
        pay_type: r.live_pay_type,
        price: r.price(),
        pay_unit: r.pay_unit().to_string(),
        in_pk: r.in_pk(),
        pk_id: r.battle_id,
        channels: Vec::new(),
        live: r.is_on_air(),
        menu: r.menu_id,
        city: r.city.clone(),
        cover2: cover2_url_of(r).unwrap_or_default(),
    }
}

fn live_probe(r: &RoomInfo) -> Probe {
    Probe {
        status: LiveStatus::Public,
        raw_status: Some(format!("menu={} type={}", r.menu_id, r.room_type)),
        flags: ProbeFlags::NONE,
        title: r.name.clone(),
        streamer: r.name.clone(),
        cover: cover_url_of(r),
        opaque: Some(ProbeData(serde_json::json!({
            "menu_id": r.menu_id,
            "real_room_id": r.real_room_id,
            "room_type": r.room_type,
        }))),
    }
}

fn offline_probe(name: &str, room_type: i64, menu_id: i64, real_room_id: i64) -> Probe {
    let mut p = Probe::offline(name.to_string(), LiveStatus::Offline);
    p.raw_status = Some(format!("type={room_type}"));
    // 与 live_probe 同构：离线 probe 也带 opaque，手动开录（force）时能拿到
    // channel 去签 token 进房（由 Agora 的 no_publisher 兜底，同 baoyu 449）。
    p.opaque = Some(ProbeData(serde_json::json!({
        "menu_id": menu_id,
        "real_room_id": real_room_id,
        "room_type": room_type,
    })));
    p
}

async fn current_identity() -> Result<DuocaiIdentity, SourceError> {
    tokio::task::spawn_blocking(duocai_agora::identity)
        .await
        .map_err(|e| SourceError::Upstream(format!("多彩身份任务失败: {e}")))?
}

/// 持久身份可能被服务端拒绝（401/403/Forbidden/LoginInit）：列表/详情明确被拒时
/// 重登一次再试。**超时、断连、业务码等瞬时失败不重登**——旧实现「任意失败就
/// relogin」会把一次网络抖动放大成换新游客身份并覆写磁盘。
async fn with_identity_retry<T, F>(f: F) -> Result<T, SourceError>
where
    T: Send + 'static,
    F: Fn(&DuocaiIdentity) -> Result<T, KiwiError> + Send + Sync + 'static,
{
    let id = current_identity().await?;
    let f = std::sync::Arc::new(f);
    let first_fn = f.clone();
    let first = tokio::task::spawn_blocking(move || first_fn(&id))
        .await
        .map_err(|e| SourceError::Upstream(format!("多彩请求任务失败: {e}")))?;
    match first {
        Ok(v) => Ok(v),
        Err(first_err) => {
            if !first_err.is_identity_rejected() {
                return Err(SourceError::Upstream(format!("多彩请求失败: {first_err}")));
            }
            let fresh = tokio::task::spawn_blocking(duocai_agora::relogin)
                .await
                .map_err(|e| SourceError::Upstream(format!("多彩重登任务失败: {e}")))??;
            tokio::task::spawn_blocking(move || f(&fresh))
                .await
                .map_err(|e| SourceError::Upstream(format!("多彩重试任务失败: {e}")))?
                .map_err(|second| {
                    SourceError::Upstream(format!(
                        "多彩请求失败（重登后仍失败）: first={first_err}; second={second}"
                    ))
                })
        }
    }
}

/// 构造一个 `platform="baoyu"` 的上下文副本：让 `Baoyu::bantang_has_name`
/// 用鲍鱼的平台配置（账号/token/host/腿），而不是多彩的。
/// `AdapterCtx` 是 `Clone`，字段全是 `Arc`，克隆很轻。
fn ctx_of_baoyu(ctx: &AdapterCtx) -> AdapterCtx {
    let mut c = ctx.clone();
    c.platform = "baoyu".to_string();
    c
}

/// 合并视图的缓存房间数（六频道按 `real_room_id` 去重）。
///
/// 用 `stale_menu`：下拉里的数量跟着最近的快照走，过期也先显示旧值，
/// 避免每 2 分钟窗口一过就掉成 0。
async fn merged_cached_count() -> i64 {
    let mut seen = HashSet::new();
    for (menu, _) in LIVE_CHANNELS {
        if let Some(rooms) = duocai_room::stale_menu(*menu).await {
            for r in rooms {
                seen.insert(r.real_room_id);
            }
        }
    }
    seen.len() as i64
}

/// 六频道结果去重合并（纯函数）：同房保留热度更高的一条，频道名做并集。
fn merge_channels(per_menu: Vec<(i64, Vec<RoomInfo>)>) -> Vec<(RoomInfo, Vec<String>)> {
    let order: HashMap<i64, usize> = LIVE_CHANNELS
        .iter()
        .enumerate()
        .map(|(i, (menu, _))| (*menu, i))
        .collect();
    let mut per_menu = per_menu;
    per_menu.sort_by_key(|(menu, _)| order.get(menu).copied().unwrap_or(usize::MAX));

    let mut merged: Vec<(RoomInfo, Vec<String>)> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    for (menu, rooms) in per_menu {
        let channel = LIVE_CHANNELS
            .iter()
            .find(|(id, _)| *id == menu)
            .map(|(_, name)| (*name).to_string())
            .unwrap_or_default();
        for room in rooms {
            match index.get(&room.real_room_id) {
                Some(&i) => {
                    let (keep, channels) = &mut merged[i];
                    if room.heat > keep.heat {
                        *keep = room;
                    }
                    if !channels.contains(&channel) {
                        channels.push(channel.clone());
                    }
                }
                None => {
                    index.insert(room.real_room_id, merged.len());
                    merged.push((room, vec![channel.clone()]));
                }
            }
        }
    }
    merged.sort_by_key(|a| std::cmp::Reverse(a.0.heat));
    merged
}

/// 现场拉多个频道（共用一条 kiwi 连接、房号去重统一拉详情）；全部失败且**确认身份被拒**
/// （401/403/Forbidden/LoginInit）时重登一次再试；超时/断连等瞬时失败不换身份。
async fn fetch_menus(menus: &[i64]) -> Result<Vec<(i64, Vec<RoomInfo>)>, SourceError> {
    let identity = current_identity().await?;
    let menus_owned = menus.to_vec();
    let run = {
        let identity = identity.clone();
        let menus = menus_owned.clone();
        move || duocai_room::fetch_menus(&identity, &menus, NET_TIMEOUT)
    };
    let first = tokio::task::spawn_blocking(run)
        .await
        .map_err(|e| SourceError::Upstream(format!("多彩频道任务失败: {e}")))?;
    let rejected = first
        .iter()
        .any(|(_, r)| r.as_ref().err().is_some_and(|e| e.is_identity_rejected()));
    if first.iter().all(|(_, r)| r.is_err()) && rejected {
        let fresh = tokio::task::spawn_blocking(duocai_agora::relogin)
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩重登任务失败: {e}")))??;
        let retry = tokio::task::spawn_blocking(move || {
            duocai_room::fetch_menus(&fresh, &menus_owned, NET_TIMEOUT)
        })
        .await
        .map_err(|e| SourceError::Upstream(format!("多彩频道重试任务失败: {e}")))?;
        return collect_menus(retry);
    }
    collect_menus(first)
}

/// 后台刷新频道快照（SWR）：不阻塞当前请求，已有刷新在飞时直接跳过。
///
/// 只用「已有旧快照可展示」的路径；首次完全无数据时仍走阻塞拉取。
fn spawn_refresh(menus: Vec<i64>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static INFLIGHT: AtomicBool = AtomicBool::new(false);
    if menus.is_empty() || INFLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    vigilrec_task::TaskSet::process_global().spawn("duocai-menu-refresh", async move {
        // 必须走带「身份失效重登一次」的 fetch_menus：裸 fetch_menus 在
        // `403 LoginInit required` 时会一路失败，旧快照永远刷不进来。
        match fetch_menus(&menus).await {
            Ok(fetched) => duocai_room::store_menus(fetched).await,
            Err(e) => tracing::warn!(error = %e, "多彩后台刷新失败"),
        }
        INFLIGHT.store(false, Ordering::Release);
    });
}

/// 汇总并发结果：部分失败只告警，全失败才算错误。
fn collect_menus(
    raw: Vec<(i64, Result<Vec<RoomInfo>, KiwiError>)>,
) -> Result<Vec<(i64, Vec<RoomInfo>)>, SourceError> {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (menu, r) in raw {
        match r {
            Ok(v) => out.push((menu, v)),
            Err(e) => errors.push(format!("{menu}: {e}")),
        }
    }
    if out.is_empty() && !errors.is_empty() {
        return Err(SourceError::Upstream(format!(
            "六频道全部失败: {}",
            errors.join("; ")
        )));
    }
    if !errors.is_empty() {
        tracing::warn!(errors = %errors.join("; "), "多彩部分频道拉取失败");
    }
    Ok(out)
}

impl DuoCai {
    /// 取一个房间的多彩房信息（主播名/封面/room_type），逐级缓存、尽量不空打上游。
    async fn room_info(menu_id: i64, room_id: i64) -> Result<Option<RoomInfo>, SourceError> {
        if let Some(rooms) = duocai_room::cached_menu(menu_id).await {
            if let Some(r) = rooms.iter().find(|r| r.real_room_id == room_id) {
                return Ok(Some(r.clone()));
            }
        }
        if let Some(hit) = duocai_room::cached_detail(room_id) {
            return Ok(hit);
        }
        let infos =
            with_identity_retry(move |id| duocai_room::fetch_infos(id, &[room_id], NET_TIMEOUT))
                .await?;
        let hit = infos.into_iter().find(|r| r.real_room_id == room_id);
        duocai_room::store_detail(room_id, hit.clone());
        Ok(hit)
    }

    /// 用半糖(449) 列表判主播是否在线：`Some(true/false)` 明确，`None` 表示列表不可用。
    /// 单独抽出来便于单测时序/回退逻辑。
    async fn bantang_online(baoyu_ctx: AdapterCtx, name: &str) -> Option<bool> {
        Baoyu::bantang_has_name(&baoyu_ctx, name).await
    }

    /// 首项「全部（去重）」+ 六个真人频道（热门/星秀/颜值/新人/舞蹈/交友）。
    pub async fn sub_platforms(_ctx: &AdapterCtx) -> Result<Vec<BaoyuSubPlatform>, SourceError> {
        let mut out = Vec::with_capacity(LIVE_CHANNELS.len() + 1);
        out.push(BaoyuSubPlatform {
            id: MERGED_PLAT_ID,
            name: "全部".to_string(),
            channel: "tui1".to_string(),
            cover: String::new(),
            room_count: merged_cached_count().await,
        });
        for (id, name) in LIVE_CHANNELS {
            out.push(BaoyuSubPlatform {
                id: *id,
                name: (*name).to_string(),
                channel: "tui1".to_string(),
                cover: String::new(),
                room_count: duocai_room::stale_menu(*id)
                    .await
                    .map_or(0, |v| v.len() as i64),
            });
        }
        Ok(out)
    }

    /// 某频道房间列表；`plat_id=0` 走六频道合并去重；有关键词时走多彩搜索接口。
    pub async fn sub_rooms(
        _ctx: &AdapterCtx,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<BaoyuRoom>, SourceError> {
        let kw = keyword.trim().to_string();
        if !kw.is_empty() {
            // 搜索**不过滤**未开播/非真人房：搜不到人比看到灰卡更糟，前端用 `live` 标注。
            let mut rooms =
                with_identity_retry(move |id| duocai_room::search_rooms(id, &kw, NET_TIMEOUT))
                    .await?;
            sort_by_heat(&mut rooms);
            return Ok(rooms.iter().map(room_to_baoyu).collect());
        }

        if plat_id == MERGED_PLAT_ID {
            return Self::merged_rooms().await;
        }

        if let Some(mut rooms) = duocai_room::cached_menu(plat_id).await {
            sort_by_heat(&mut rooms);
            return Ok(rooms.iter().map(room_to_baoyu).collect());
        }

        // 过期快照（含进程启动时从磁盘灌入的）**不能直接返回**：那会让用户打开
        // 弹窗看到重启前的旧列表。先阻塞刷新一次，拿到新数据再返回；只有上游
        // 失败才退回旧快照（面板至少有内容）并后台重试。
        let stale = duocai_room::stale_menu(plat_id).await;
        match with_identity_retry(move |id| duocai_room::fetch_menu(id, plat_id, NET_TIMEOUT)).await
        {
            Ok(mut rooms) => {
                sort_by_heat(&mut rooms);
                duocai_room::store_menu(plat_id, rooms.clone()).await;
                Ok(rooms.iter().map(room_to_baoyu).collect())
            }
            Err(e) => {
                let Some(mut rooms) = stale else {
                    return Err(e);
                };
                tracing::warn!(error = %e, menu = plat_id, "多彩频道列表刷新失败，退回旧快照");
                spawn_refresh(vec![plat_id]);
                sort_by_heat(&mut rooms);
                Ok(rooms.iter().map(room_to_baoyu).collect())
            }
        }
    }

    /// 批量刷新在线真值（卡片定时轮询用）：返回 `{real_room_id: f12==2}`。
    ///
    /// 只打一次 `/room/get_info_by_ids`，不翻页、不渲染，成本极低。
    pub async fn online_status(ids: Vec<i64>) -> Result<HashMap<i64, bool>, SourceError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        with_identity_retry(move |id| duocai_room::refresh_on_air(id, &ids, NET_TIMEOUT)).await
    }

    /// 六频道合并去重视图：按 `real_room_id` 去重，`channels` 记归属，按热度降序。
    async fn merged_rooms() -> Result<Vec<BaoyuRoom>, SourceError> {
        // 新鲜快照直接用；过期/磁盘快照先阻塞刷新（与单频道同口径，避免打开
        // 弹窗看到重启前的旧列表）；刷新失败才退回旧快照 + 后台重试。
        let mut per_menu: Vec<(i64, Vec<RoomInfo>)> = Vec::new();
        let mut missing: Vec<i64> = Vec::new();
        for (menu, _) in LIVE_CHANNELS {
            if let Some(v) = duocai_room::cached_menu(*menu).await {
                per_menu.push((*menu, v));
            } else {
                if let Some(v) = duocai_room::stale_menu(*menu).await {
                    per_menu.push((*menu, v));
                }
                missing.push(*menu);
            }
        }
        if !missing.is_empty() {
            match fetch_menus(&missing).await {
                Ok(fetched) => {
                    duocai_room::store_menus(fetched.clone()).await;
                    let fresh: HashMap<i64, Vec<RoomInfo>> = fetched.into_iter().collect();
                    for (menu, rooms) in per_menu.iter_mut() {
                        if let Some(new) = fresh.get(menu) {
                            *rooms = new.clone();
                        }
                    }
                    for (menu, rooms) in fresh {
                        if !per_menu.iter().any(|(m, _)| *m == menu) {
                            per_menu.push((menu, rooms));
                        }
                    }
                    // 部分频道刷新失败（`fetch_menus` 只在全失败时报错）：失败频道
                    // 的 `cached_menu` 仍是 None，交给后台再刷。
                    let mut retry: Vec<i64> = Vec::new();
                    for m in &missing {
                        if duocai_room::cached_menu(*m).await.is_none() {
                            retry.push(*m);
                        }
                    }
                    if !retry.is_empty() {
                        spawn_refresh(retry);
                    }
                }
                Err(e) => {
                    if per_menu.is_empty() {
                        // 内存和磁盘都没有、刷新又失败：只能报错。
                        return Err(e);
                    }
                    tracing::warn!(error = %e, "多彩合并列表刷新失败，退回旧快照");
                    spawn_refresh(missing);
                }
            }
        }

        // 2) 去重合并：同房出现在多频道时保留热度更高的一条，频道名做并集。
        Ok(merge_channels(per_menu)
            .into_iter()
            .map(|(room, channels)| {
                let mut out = room_to_baoyu(&room);
                out.channels = channels;
                out
            })
            .collect())
    }

    /// 多彩游客登录（强制重登一次并覆写身份，设备取当前身份所在设备对或池内选定设备）。
    pub async fn guest_login_now(_ctx: &AdapterCtx) -> Result<bool, SourceError> {
        tokio::task::spawn_blocking(move || duocai_agora::ensure_login(NET_TIMEOUT))
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩游客登录任务失败: {e}")))?
            .map(|_| true)
    }

    /// 手动换新机：随机新 deviceUUID 游客登录并固化（成功后设备号与身份都切换）。
    pub async fn rotate_device_now(_ctx: &AdapterCtx) -> Result<DuocaiIdentity, SourceError> {
        tokio::task::spawn_blocking(duocai_agora::rotate_device)
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩换新机任务失败: {e}")))?
    }

    /// 多彩账号短信验证码：用当前设备身份发码（`/login/sms_vcode_create`）。
    pub async fn send_sms_code(_ctx: &AdapterCtx, mobile: String) -> Result<(), SourceError> {
        tokio::task::spawn_blocking(move || duocai_agora::send_sms_code(&mobile))
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩发码任务失败: {e}")))?
    }

    /// 多彩账号验证码登录（`/login/mobile`）：成功后持久化账号身份（kind=member）。
    pub async fn login_account_now(
        _ctx: &AdapterCtx,
        mobile: String,
        code: String,
    ) -> Result<DuocaiIdentity, SourceError> {
        tokio::task::spawn_blocking(move || duocai_agora::login_account(&mobile, &code))
            .await
            .map_err(|e| SourceError::Upstream(format!("多彩账号登录任务失败: {e}")))?
    }

    /// 已登录账号手机号（仅内存/磁盘身份读取，不发网络）。
    pub fn account_mobile() -> String {
        duocai_agora::identity_mobile().unwrap_or_default()
    }

    /// 多彩登录态快照：按持久身份的 kind 区分账号（member）/ 游客（guest）。
    pub async fn token_state(_ctx: &AdapterCtx) -> Result<TokenState, SourceError> {
        let (ok, exp) = duocai_agora::identity_state();
        let kind = if ok {
            duocai_agora::identity_kind().unwrap_or_else(|| "guest".to_string())
        } else {
            "none".to_string()
        };
        Ok(TokenState {
            member: ok && kind == "member",
            guest: ok && kind == "guest",
            active: match kind.as_str() {
                "member" => "member",
                "guest" => "guest",
                _ => "none",
            },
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

    async fn probe(&self, _ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let (menu_id, room_id) = parse_duocai_url(room.url)?;

        // 1) 先拿多彩房信息（主要为了主播名，以及供 f28 兜底）。
        //    频道快照 → 详情缓存 → 现场 fetch_infos，逐级取，尽量不空打上游。
        //    拿不到（上游临时错误）不拦本函数：半糖(449) 才是权威判据，不能因
        //    多彩信息失败把整轮探活判成报错。
        let info: Option<RoomInfo> = Self::room_info(menu_id, room_id).await.ok().flatten();
        let name = info
            .as_ref()
            .map(|r| r.name.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if room.name.trim().is_empty() {
                    None
                } else {
                    Some(room.name.trim().to_string())
                }
            })
            .unwrap_or_default();

        // 2) 用半糖(449) 列表做权威在线判据：主播名在列表里=在线，不在=离线。
        //    半糖列表挂的都是真在播房间，比多彩 f28==2（下播也留着）准得多。
        //    构造一个 platform="baoyu" 的上下文，复用鲍鱼账号/token/host。
        if let Some(verdict) = Self::bantang_online(ctx_of_baoyu(_ctx), &name).await {
            return Ok(if verdict {
                // 半糖确认在线：多彩房信息只用于补元信息（封面/标题），拿不到也无妨。
                info.as_ref().map(live_probe).unwrap_or_else(|| {
                    let mut p = offline_probe(&name, 0, menu_id, room_id);
                    p.status = LiveStatus::Public;
                    p.raw_status = Some("bantang=online".to_string());
                    p
                })
            } else {
                // 半糖列表里没有 = 真离线。此时即使多彩 f28==2 也不采信。
                offline_probe(
                    &name,
                    info.as_ref().map(|r| r.room_type).unwrap_or(0),
                    menu_id,
                    room_id,
                )
            });
        }

        // 3) 半糖列表不可用（无登录态/网络/不完整）→ 回退多彩自身 `is_on_air()`
        //    （`f28==2` 真人房型 + `f12==2` 在播）；只认 `is_live()` 会把下播房
        //    也判在线。真正在播与否仍由编排器的 Agora `no_publisher` 实测兜底。
        match info {
            Some(r) if r.is_on_air() => Ok(live_probe(&r)),
            Some(r) => Ok(offline_probe(
                if name.is_empty() { &r.name } else { &name },
                r.room_type,
                menu_id,
                room_id,
            )),
            None => {
                // 两路都失败（多彩房信息拿不到 + 半糖列表不可用）是不可判定，
                // 不能硬判 Offline（会把在线房间误删）。落 Unknown，下一轮自然重试。
                let mut p = offline_probe(room.name, 0, menu_id, room_id);
                p.status = LiveStatus::Unknown;
                Ok(p)
            }
        }
    }

    async fn resolve(&self, _ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        // 不在入口按 `probe.live` 直接拒绝：手动开录要求「平台说离线也真的试一次」，
        // 由 Agora 的「无发布者/首帧超时」给出真实结论。拿不到 channel 时，若探测
        // 本身就是离线则按 `Offline` 返回（与 baoyu 半糖 449 同一标准逻辑）。
        let was_live = probe.live();
        let d = probe.opaque.as_ref().ok_or_else(|| {
            if was_live {
                SourceError::Upstream("duocai probe 缺少 opaque".into())
            } else {
                SourceError::Offline
            }
        })?;
        let channel =
            d.0.get("real_room_id")
                .and_then(|v| v.as_i64())
                .filter(|v| *v > 0)
                .map(|v| v.to_string())
                .ok_or_else(|| {
                    if was_live {
                        SourceError::Upstream("duocai probe 缺少 real_room_id".into())
                    } else {
                        SourceError::Offline
                    }
                })?;

        // 与半糖(449)同一份实现：`duocai_agora::sign_web_rtc_plan`（签发 +
        // string_uid 派生 + ProxyLeg::Direct 全在那边，2026-12-15 统一）。
        Ok(StreamPlan::WebRtc(
            duocai_agora::sign_web_rtc_plan(&channel).await?,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn matches_duocai_scheme() {
        assert!(DuoCai.matches("duocai://6/123"));
        assert!(DuoCai.matches("duocai://877109"));
        assert!(!DuoCai.matches("baoyu://449/123"));
    }

    #[test]
    fn parse_url_with_menu() {
        assert_eq!(
            parse_duocai_url("duocai://202/740255908").unwrap(),
            (202, 740255908)
        );
    }

    #[test]
    fn parse_url_defaults_menu() {
        assert_eq!(
            parse_duocai_url("duocai://740255908").unwrap(),
            (DEFAULT_MENU, 740255908)
        );
        assert_eq!(parse_duocai_url("6/740255908").unwrap(), (6, 740255908));
    }

    #[test]
    fn parse_url_rejects_garbage() {
        assert!(parse_duocai_url("duocai://").is_err());
        assert!(parse_duocai_url("duocai://abc/123").is_err());
        assert!(parse_duocai_url("duocai://6/abc").is_err());
    }

    #[test]
    fn name_is_duocai() {
        assert_eq!(<DuoCai as SourceAdapter>::name(&DuoCai), "duocai");
    }

    /// 离线 probe 也要带 opaque 的 channel：手动开录（force）时 resolve 才能
    /// 照常签 token 进房，由 Agora no_publisher 兜底（与 baoyu 449 同标准）。
    #[test]
    fn offline_probe_carries_channel_opaque() {
        let p = offline_probe("room", 0, 6, 740255908);
        assert!(!p.live());
        let d = p.opaque.expect("offline probe opaque");
        assert_eq!(d.0["menu_id"], 6);
        assert_eq!(d.0["real_room_id"], 740255908);
    }

    fn room(id: i64, menu: i64, heat: u64) -> RoomInfo {
        RoomInfo {
            real_room_id: id,
            menu_id: menu,
            name: format!("room{id}"),
            cover: None,
            cover_path: None,
            room_type: 2,
            viewers: heat * 2,
            heat,
            live_pay_type: 0,
            live_fee: 0,
            battle_id: 0,
            battle_info_id: 0,
            on_air: true,
            city: "杭州市".into(),
            cover2: None,
            cover2_path: None,
        }
    }

    /// 合并视图：同房去重（保留高热度）、频道名并集、结果按热度降序。
    #[test]
    fn merge_channels_dedups_and_unions() {
        let per_menu = vec![
            (6, vec![room(1, 6, 100), room(2, 6, 50)]),
            (202, vec![room(1, 202, 120), room(3, 202, 300)]),
        ];
        let merged = merge_channels(per_menu);
        assert_eq!(
            merged
                .iter()
                .map(|(r, _)| r.real_room_id)
                .collect::<Vec<_>>(),
            vec![3, 1, 2]
        );
        let hit = merged
            .iter()
            .find(|(r, _)| r.real_room_id == 1)
            .expect("room 1");
        assert_eq!(hit.0.heat, 120, "同房应保留热度更高的一条");
        assert_eq!(hit.1, vec!["热门", "星秀"], "频道归属应做并集");
        assert_eq!(merged[0].1, vec!["星秀"]);
    }
}
