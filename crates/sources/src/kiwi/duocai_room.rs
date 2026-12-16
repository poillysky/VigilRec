//! 多彩 9648 `/go/ws/chat`：房间列表、详情、搜索。
//!
//! 逐字段对齐参考项目 `go_ws_client.py`：
//! - `/room/list`：`f1=页码(0,2,4…)`、`f2=menu_id`、`f4="tui1"`，返回 packed zigzag 房号；
//! - `/room/get_info_by_ids`：`f1=packed 房号`，返回 repeated 房间记录；
//! - `/room/list` 搜索：`f1=2`、`f2=12`、`f3=关键词`。
//!
//! 这里只负责协议与缓存，不碰录制；录制统一由 `StreamPlan::WebRtc` 走通用 Agora 通道。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::bootstrap::bootstrap_session;
use super::pb::{parse_fields, parse_proto, pb_bytes, pb_int, pb_string, varint, PbValue};
use super::ws::{endpoint_9648, WsClient};
use super::DuocaiIdentity;
use super::KiwiError;
use crate::adapters::list_cache::ListCache;

/// 真人频道（`f2`）：
/// - `202` = 星秀、`206` = 颜值、`216` = 舞蹈、`208` = 交友（对齐 `docs/04` 频道表）；
/// - `204` = 女神（App「女神」页的 `疯狂女团`/`05白百何`/`小乖` 都落在 f2/f3=204）；
/// - `210` = 音乐（昵称多为 🎤/🎶）。
pub(crate) const LIVE_CHANNELS: &[(i64, &str)] = &[
    (6, "热门"),
    (202, "星秀"),
    (206, "颜值"),
    (204, "女神"),
    (216, "舞蹈"),
    (208, "交友"),
    (210, "音乐"),
];

/// 默认频道：热门聚合。
pub(crate) const DEFAULT_MENU: i64 = 6;

/// 真人房标记（`f28==2`）；`f28==6` 是游戏房。
const ROOM_TYPE_LIVE: i64 = 2;

const MAX_PAGE: i64 = 62;
/// 详情批量拉取条数：50→150（实测单批 150 条可正常返回 29KB、150 条记录），
/// 详情请求降到约 1/3，字段/过滤口径不变。
const DETAIL_BATCH: usize = 150;

/// 频道列表「新鲜」窗口：窗口内直接返回内存快照，不回源。
///
/// 过期不等于不可用——`stale_menu` 仍返回旧快照（失败兜底），调用方应优先
/// 回源刷新、刷新失败才用它，避免打开列表看到隔夜数据。
const MENU_TTL: Duration = Duration::from_secs(120);

/// 单房详情缓存 TTL：在线判定要求更新鲜，比列表短。
const DETAIL_TTL: Duration = Duration::from_secs(30);

/// 磁盘快照文件名（落在 `<data_dir>/state/` 下，与封面缓存同目录）。
const SNAPSHOT_NAME: &str = "duocai_menus.json";

/// 搜索结果条目（`/room/list` 搜索的 `f5` 记录：`f1` zigzag 房号、`f2` 头像、`f3` 昵称）。
#[derive(Debug, Clone)]
pub(crate) struct SearchHit {
    pub id: i64,
    pub name: String,
    /// 头像：多为私有相对路径（`/u/...`），少数是完整 http(s) 地址。
    pub avatar: String,
}

/// 一个多彩房间的稳定字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoomInfo {
    pub real_room_id: i64,
    pub menu_id: i64,
    pub name: String,
    /// 绝对 http(s) 封面（多彩很少下发；通常走 `cover_path`）。
    pub cover: Option<String>,
    /// `f20` 私有图片通道相对路径（如 `/u/1672/4815/28/head/x.jpg`），
    /// 由 `kiwi::cover` 直连 7955 取图。
    pub cover_path: Option<String>,
    pub room_type: i64,
    /// `f21`：平台侧人气原始值（界面显示为其一半）。
    pub viewers: u64,
    /// 界面热度 = `f21 / 2`（主文档 §35 实测对齐）。
    pub heat: u64,
    /// `f9` livePayType：0=免费，2=按场，4=按分钟（主文档 §37 实测）。
    pub live_pay_type: i64,
    /// `f10` liveFee：平台原始价（展示价为其一半，实测均为偶数）。
    pub live_fee: i64,
    /// `f14` battleId：非 0 表示正在 PK（两间房共享同一个值，§37 实测）。
    pub battle_id: i64,
    /// `f15` battleInfoId：PK 附加信息 id，通常与 battleId 同时出现。
    pub battle_info_id: i64,
    /// `f12 == 2`：**在播真值**（实测 49~50/50 命中，个别不在播的房干脆没有 f12）。
    /// 之前用「`f21 > 0` + 半糖兜底」只是猜测，f12 才是服务端给的 onAir。
    pub on_air: bool,
    /// `f5`：城市明文（实测「杭州市」「徐匯區」），可直接展示/筛选。
    pub city: String,
    /// `f31`：第二张图（竖版封面/侧脸），与 `f20` 同目录。
    pub cover2: Option<String>,
    /// `f31` 为私有相对路径时落在这里（7955 取图用）。
    pub cover2_path: Option<String>,
}

impl RoomInfo {
    /// 真人直播房：`f28 == 2`（`f28 == 6` 是快三/百家乐等游戏聊天房）。
    pub(crate) fn is_live(&self) -> bool {
        self.room_type == ROOM_TYPE_LIVE
    }

    /// 真在播：真人房型 + `f12 == 2`（`f8` 恒为 2，无区分度）。
    pub(crate) fn is_on_air(&self) -> bool {
        self.is_live() && self.on_air
    }

    /// 付费房判定：`livePayType != 0`（`liveFee` 兜底）。
    pub(crate) fn is_paid(&self) -> bool {
        self.live_pay_type != 0 || self.live_fee > 0
    }

    /// 展示价 = `liveFee / 2`（与 `f21` 热度同款「服务端存两倍」）。
    pub(crate) fn price(&self) -> i64 {
        if self.live_fee > 0 {
            self.live_fee / 2
        } else {
            0
        }
    }

    /// 计价单位：`minute` / `session` / 空。2=按场、4=按分钟（§37 实测）。
    pub(crate) fn pay_unit(&self) -> &'static str {
        match self.live_pay_type {
            2 => "session",
            4 => "minute",
            _ => "",
        }
    }

    /// 是否正在 PK：`battleId != 0`（`battleInfoId` 兜底）。
    pub(crate) fn in_pk(&self) -> bool {
        self.battle_id != 0 || self.battle_info_id != 0
    }

    /// 卡片展示态：多彩 ws 只有 `f28==2`（真人房分类），永远为真，拿不到权威
    /// 「真在播」（参考项目 `live_in`）。因此这里把 `f28==2` 视为**候选在线**，
    /// 真正的在播与否由编排器用 Agora 实测 `no_publisher` 兜底。前端据此把有多
    /// 人气的候选房显示在线，避免全部转灰但又不保证真在播。
    pub(crate) fn online_hint(&self) -> bool {
        self.is_on_air()
    }
}

fn menu_cache() -> &'static ListCache<Vec<RoomInfo>> {
    static C: OnceLock<ListCache<Vec<RoomInfo>>> = OnceLock::new();
    C.get_or_init(|| ListCache::new(MENU_TTL, crate::adapters::list_cache::MAX_STALE))
}

fn menu_key(menu_id: i64) -> String {
    menu_id.to_string()
}

fn detail_cache() -> &'static Mutex<HashMap<i64, (Option<RoomInfo>, Instant)>> {
    type DetailCache = HashMap<i64, (Option<RoomInfo>, Instant)>;
    static C: OnceLock<Mutex<DetailCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 磁盘快照是否已尝试灌入内存（由 `ensure_snapshot_loaded` 的 `OnceCell` 保证）。
/// 快照文件路径：`<data_dir>/state/duocai_menus.json`。
///
/// 不新增 config 字段：与 signer 的身份文件同款约定，`VIGILREC_DATA_DIR`
/// 可覆写，默认 `./data`（进程工作目录）。
fn snapshot_path() -> PathBuf {
    let base = std::env::var("VIGILREC_DATA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "./data".to_string());
    PathBuf::from(base).join("state").join(SNAPSHOT_NAME)
}

fn read_snapshot() -> Option<(HashMap<i64, Vec<RoomInfo>>, Duration)> {
    let path = snapshot_path();
    let raw = std::fs::read_to_string(&path).ok()?;
    let map = serde_json::from_str(&raw).ok()?;
    // 快照的真实年龄由文件 mtime 推算：进程重启后直接把「几小时前的列表」
    // 当新鲜数据用，正是「打开还是昨晚列表」的根源。
    let age = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| vigilrec_config::clock::wall().duration_since(t).ok())
        .unwrap_or(Duration::ZERO);
    Some((map, age))
}

fn write_snapshot(snapshot: &HashMap<i64, Vec<RoomInfo>>) {
    let path = snapshot_path();
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_vec(snapshot) else {
        return;
    };
    // 临时文件 + rename：进程被杀也不会留下半个 JSON。
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 首次访问缓存时把磁盘快照灌入内存。
///
/// 用 `seed` 按真实年龄写入：文件只有几秒前就算新鲜，几小时前则必然过期，
/// 回源失败也不兜底（`ListCache::MAX_STALE` 之外宁可直接报错）。
async fn ensure_snapshot_loaded() {
    static LOADED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    LOADED
        .get_or_init(|| async {
            let Some((snap, age)) = read_snapshot() else {
                return;
            };
            for (menu, rooms) in snap {
                menu_cache().seed(&menu_key(menu), rooms, age).await;
            }
        })
        .await;
}

/// 命中**新鲜**的频道快照。
pub(crate) async fn cached_menu(menu_id: i64) -> Option<Vec<RoomInfo>> {
    ensure_snapshot_loaded().await;
    menu_cache().fresh(&menu_key(menu_id)).await
}

/// 任意快照（含过期与磁盘恢复）：调用方应先回源刷新，刷新失败才退回它。
pub(crate) async fn stale_menu(menu_id: i64) -> Option<Vec<RoomInfo>> {
    ensure_snapshot_loaded().await;
    menu_cache().peek(&menu_key(menu_id)).await
}

pub(crate) async fn store_menu(menu_id: i64, rooms: Vec<RoomInfo>) {
    store_menus(vec![(menu_id, rooms)]).await;
}

/// 批量写入多个频道并**一次性**落盘（六频道刷新只写一次磁盘）。
pub(crate) async fn store_menus(batch: Vec<(i64, Vec<RoomInfo>)>) {
    if batch.is_empty() {
        return;
    }
    for (menu, rooms) in batch {
        menu_cache().put(&menu_key(menu), rooms).await;
    }
    let snapshot: HashMap<i64, Vec<RoomInfo>> = menu_cache()
        .snapshot()
        .await
        .into_iter()
        .filter_map(|(k, v)| k.parse::<i64>().ok().map(|k| (k, v)))
        .collect();
    write_snapshot(&snapshot);
}

/// 命中未过期的单房详情；`Some(None)` 表示「确认不在播」的负缓存。
pub(crate) fn cached_detail(id: i64) -> Option<Option<RoomInfo>> {
    let g = detail_cache().lock().unwrap_or_else(|e| e.into_inner());
    g.get(&id)
        .filter(|(_, at)| at.elapsed() <= DETAIL_TTL)
        .map(|(room, _)| room.clone())
}

pub(crate) fn store_detail(id: i64, room: Option<RoomInfo>) {
    let mut g = detail_cache().lock().unwrap_or_else(|e| e.into_inner());
    g.insert(id, (room, vigilrec_config::clock::mono()));
}

/// 拉一个频道当前全部真人房（列表翻页 + 批量详情）。
pub(crate) fn fetch_menu(
    identity: &DuocaiIdentity,
    menu_id: i64,
    timeout: Duration,
) -> Result<Vec<RoomInfo>, KiwiError> {
    let mut client = DuoCaiRoomClient::open(identity, timeout)?;
    let ids = client.list_ids(menu_id)?;
    let rooms = client.infos(&ids)?;
    // 与 Python 侧一致：真人房型 + f12==2（真在播）才算列表房。
    Ok(rooms.into_iter().filter(RoomInfo::is_on_air).collect())
}

/// 多个频道共用**一条** kiwi 连接拉取，返回 `(menu_id, 结果)`。
///
/// 合并视图要一次拿六个频道：旧实现每频道各开一条连接（6 次 bootstrap /
/// 握手 / login-init），且跨频道重复房间各拉一遍详情。现在共用一条连接：
/// 1 次 setup + 逐频道翻页取房号，全部房号去重后统一按批拉一次详情，
/// 再按频道归属过滤 `is_on_air` 回填——上游接口与过滤口径完全不变。
pub(crate) fn fetch_menus(
    identity: &DuocaiIdentity,
    menus: &[i64],
    timeout: Duration,
) -> Vec<(i64, Result<Vec<RoomInfo>, KiwiError>)> {
    if menus.is_empty() {
        return Vec::new();
    }
    let mut client = match DuoCaiRoomClient::open(identity, timeout) {
        Ok(c) => c,
        Err(e) => {
            let msg = e.to_string();
            return menus
                .iter()
                .map(|m| (*m, Err(KiwiError::msg(msg.clone()))))
                .collect();
        }
    };

    let mut per_menu: Vec<(i64, Result<Vec<i64>, KiwiError>)> = Vec::with_capacity(menus.len());
    let mut all_ids: Vec<i64> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for &menu in menus {
        match client.list_ids(menu) {
            Ok(ids) => {
                for &id in &ids {
                    if seen.insert(id) {
                        all_ids.push(id);
                    }
                }
                per_menu.push((menu, Ok(ids)));
            }
            Err(e) => per_menu.push((menu, Err(e))),
        }
    }

    // 所有频道房号去重后统一拉详情；任一批失败只让涉及该批的频道报错。
    let mut details: HashMap<i64, RoomInfo> = HashMap::with_capacity(all_ids.len());
    let mut failed: HashSet<i64> = HashSet::new();
    for chunk in all_ids.chunks(DETAIL_BATCH) {
        match client.infos_batch(chunk) {
            Ok(rooms) => {
                for r in rooms {
                    details.insert(r.real_room_id, r);
                }
            }
            Err(_) => {
                for &id in chunk {
                    failed.insert(id);
                }
            }
        }
    }

    per_menu
        .into_iter()
        .map(|(menu, ids_res)| {
            let res = match ids_res {
                Err(e) => Err(e),
                Ok(ids) => {
                    if ids.iter().any(|id| failed.contains(id)) {
                        Err(KiwiError::msg("多彩房间详情批次拉取失败"))
                    } else {
                        Ok(ids
                            .iter()
                            .filter_map(|id| details.get(id))
                            .filter(|r| r.is_on_air())
                            .cloned()
                            .collect())
                    }
                }
            };
            (menu, res)
        })
        .collect()
}

/// 按关键词搜索真人房；未开播/非真人房也保留（`room_type=0`，前端标「未开播」）。
pub(crate) fn search_rooms(
    identity: &DuocaiIdentity,
    keyword: &str,
    timeout: Duration,
) -> Result<Vec<RoomInfo>, KiwiError> {
    let mut client = DuoCaiRoomClient::open(identity, timeout)?;
    let hits = client.search_ids(keyword)?;
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
    let details = client.infos(&ids)?;
    let mut by_id: HashMap<i64, RoomInfo> = HashMap::new();
    for r in details {
        by_id.insert(r.real_room_id, r);
    }
    // 以搜索结果为序：详情命中的用详情（字段全），未命中的用搜索记录合成。
    // 这里**不过滤** `is_live`：搜索要能看到没开播/非真人房，否则用户搜不到人。
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        match by_id.remove(&h.id) {
            Some(mut r) => {
                if r.name.trim().is_empty() {
                    r.name = h.name;
                }
                out.push(r);
            }
            None => out.push(search_only(&h)),
        }
    }
    Ok(out)
}

/// 单房/少量详情（probe 未命中缓存时使用）。
pub(crate) fn fetch_infos(
    identity: &DuocaiIdentity,
    ids: &[i64],
    timeout: Duration,
) -> Result<Vec<RoomInfo>, KiwiError> {
    let mut client = DuoCaiRoomClient::open(identity, timeout)?;
    client.infos(ids)
}

pub(crate) struct DuoCaiRoomClient {
    client: WsClient,
    seq: i32,
    timeout: Duration,
}

impl DuoCaiRoomClient {
    fn open(identity: &DuocaiIdentity, timeout: Duration) -> Result<Self, KiwiError> {
        Self::open_at(identity, timeout, None, None)
    }

    /// 带入口覆盖的打开：`route_id` 换服务路由、`addr` 强制指定 IP/端口
    /// （`bins/duocai-biz` 调新接口时用）。
    pub(crate) fn open_at(
        identity: &DuocaiIdentity,
        timeout: Duration,
        addr: Option<(String, u16)>,
        route_id: Option<u32>,
    ) -> Result<Self, KiwiError> {
        if identity.jwt.trim().is_empty() || identity.apns.trim().is_empty() {
            return Err(KiwiError::msg("多彩身份缺少 jwt/apns"));
        }
        let session = bootstrap_session(timeout)?;
        let mut endpoint = endpoint_9648();
        if let Some(rid) = route_id {
            endpoint.route_id = rid;
        }
        // 默认地址由节点池动态解析（dns 名 kiwi_go）的**候选逐个试握手**；取不到回退 ENDPOINT_9648 静态。
        let mut client = match addr {
            Some((host, port)) => {
                let mut c =
                    WsClient::new_at(&identity.jwt, &session, endpoint.clone(), host, port)?;
                c.connect(timeout)?;
                c
            }
            None => WsClient::connect_any(
                &identity.jwt,
                &session,
                endpoint.clone(),
                (timeout / 3).max(Duration::from_millis(800)),
            )?,
        };
        let mut login = pb_string(1, &identity.apns);
        login.extend_from_slice(&pb_string(2, &identity.jwt));
        // login_ver 可用环境变量覆盖（服务端版本门禁），默认取端点常量。
        login.extend_from_slice(&pb_string(
            3,
            &super::env_param("DUOCAI_LOGIN_VER", endpoint.login_ver),
        ));
        client
            .request("/login/init", &login, 1, 3, timeout)
            .map_err(|e| KiwiError::msg(format!("多彩 login/init 失败: {e}")))?;
        Ok(Self {
            client,
            seq: 2,
            timeout,
        })
    }

    fn request_inner(&mut self, path: &str, body: &[u8]) -> Result<Vec<u8>, KiwiError> {
        self.request_method(path, body, 3)
    }

    /// 通用业务调用：任意 path / method / protobuf body（调试新接口用，见 `kiwi::biz`）。
    pub(crate) fn raw_call(
        &mut self,
        path: &str,
        body: &[u8],
        method: i32,
    ) -> Result<Vec<u8>, KiwiError> {
        self.request_method(path, body, method)
    }

    /// `method`：1=GET、2=POST、3=PUT（实测 `/room/list` 需 3，`/config/get_server_time` 需 1）。
    fn request_method(
        &mut self,
        path: &str,
        body: &[u8],
        method: i32,
    ) -> Result<Vec<u8>, KiwiError> {
        let id = self.seq;
        self.seq += 1;
        let resp = self
            .client
            .request(path, body, id, method, self.timeout)
            .map_err(|e| KiwiError::msg(format!("多彩 {path} 失败: {e}")))?;
        decode_inner(&resp)
    }

    fn list_ids(&mut self, menu_id: i64) -> Result<Vec<i64>, KiwiError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut empty_pages = 0;
        let mut page = 0i64;
        while page <= MAX_PAGE {
            let mut body = pb_int(1, page);
            body.extend_from_slice(&pb_int(2, menu_id));
            body.extend_from_slice(&pb_string(4, "tui1"));
            let inner = self.request_inner("/room/list", &body)?;
            let packed = parse_proto(&inner)
                .get(&1)
                .and_then(PbValue::as_bytes)
                .unwrap_or_default()
                .to_vec();
            let ids = decode_packed_zigzag(&packed);
            let mut fresh = 0usize;
            for id in ids {
                if id > 0 && seen.insert(id) {
                    out.push(id);
                    fresh += 1;
                }
            }
            if fresh == 0 {
                empty_pages += 1;
                if empty_pages >= 2 {
                    break;
                }
            } else {
                empty_pages = 0;
            }
            page += 2;
        }
        Ok(out)
    }

    fn search_ids(&mut self, keyword: &str) -> Result<Vec<SearchHit>, KiwiError> {
        let mut body = pb_int(1, 2);
        body.extend_from_slice(&pb_int(2, 12));
        body.extend_from_slice(&pb_string(3, keyword));
        body.extend_from_slice(&pb_string(4, "tui1"));
        let inner = self.request_inner("/room/list", &body)?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (field, wire, value) in parse_fields(&inner) {
            if field != 5 || wire != 2 {
                continue;
            }
            let PbValue::Bytes(record) = value else {
                continue;
            };
            let f = parse_proto(&record);
            let Some(id) = f.get(&1).and_then(PbValue::as_u64).map(zigzag) else {
                continue;
            };
            if id <= 0 || !seen.insert(id) {
                continue;
            }
            let name = f
                .get(&3)
                .and_then(PbValue::as_bytes)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            let avatar = f
                .get(&2)
                .and_then(PbValue::as_bytes)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            out.push(SearchHit { id, name, avatar });
        }
        Ok(out)
    }

    fn infos(&mut self, ids: &[i64]) -> Result<Vec<RoomInfo>, KiwiError> {
        let mut out = Vec::new();
        for chunk in ids.chunks(DETAIL_BATCH) {
            out.extend(self.infos_batch(chunk)?);
        }
        Ok(out)
    }

    /// 单批 `/room/get_info_by_ids`。
    fn infos_batch(&mut self, ids: &[i64]) -> Result<Vec<RoomInfo>, KiwiError> {
        let mut packed = Vec::new();
        for id in ids {
            packed.extend_from_slice(&varint(*id as u64));
        }
        let body = pb_bytes(1, &packed);
        let inner = self.request_inner("/room/get_info_by_ids", &body)?;
        let mut out = Vec::new();
        for (field, wire, value) in parse_fields(&inner) {
            if field != 1 || wire != 2 {
                continue;
            }
            let PbValue::Bytes(record) = value else {
                continue;
            };
            if let Some(room) = parse_room_record(&record) {
                out.push(room);
            }
        }
        Ok(out)
    }
}

pub(crate) fn decode_inner(resp: &HashMap<i32, PbValue>) -> Result<Vec<u8>, KiwiError> {
    let outer = resp.get(&2).and_then(PbValue::as_bytes).unwrap_or_default();
    // 服务端在 403/405 这类网关拒绝时回的是 **JSON 文本**而不是 protobuf
    // （实测：`{"error":"error: code = 403 reason = Forbidden"}`），必须先识别，
    // 否则会被当成业务 protobuf 解析出一个「code=0 msg=」的假错误。
    if outer.first() == Some(&b'{') {
        return Err(KiwiError::msg(format!(
            "多彩接口错误 {}",
            String::from_utf8_lossy(&outer[..outer.len().min(200)])
        )));
    }
    let mid = parse_proto(outer);
    if let Some(inner) = mid.get(&2).and_then(PbValue::as_bytes) {
        return Ok(inner.to_vec());
    }
    // 业务错误壳：`{1: {1: code, 2: msg}}`。
    if let Some(wrapper_bytes) = mid.get(&1).and_then(PbValue::as_bytes) {
        let wrapper = parse_proto(wrapper_bytes);
        let code = wrapper.get(&1).and_then(PbValue::as_u64).unwrap_or(0);
        let msg = wrapper
            .get(&2)
            .and_then(PbValue::as_bytes)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        if code != 0 {
            let tail = &outer[..outer.len().min(48)];
            return Err(KiwiError::msg(format!(
                "多彩接口错误 code={code} msg={msg} raw={}",
                super::crypto::hex_encode(tail)
            )));
        }
    }
    // 其余接口的 body 直接就是返回值（实测 `/config/get_server_time` = `{2: varint}`）。
    Ok(outer.to_vec())
}

/// 搜索结果合成房间：详情接口没返回这条（未开播/已下架）时用它兜底，
/// `room_type=0` 表示「非真人直播房」，前端据此打「未开播」标。
fn search_only(hit: &SearchHit) -> RoomInfo {
    let (cover, cover_path) = split_cover(if hit.avatar.trim().is_empty() {
        None
    } else {
        Some(hit.avatar.clone())
    });
    RoomInfo {
        real_room_id: hit.id,
        menu_id: 0,
        name: hit.name.clone(),
        cover,
        cover_path,
        room_type: 0,
        viewers: 0,
        heat: 0,
        live_pay_type: 0,
        live_fee: 0,
        battle_id: 0,
        battle_info_id: 0,
        on_air: false,
        city: String::new(),
        cover2: None,
        cover2_path: None,
    }
}

/// 批量刷新在线真值：返回 `{real_room_id: f12==2}`。
///
/// 只打 `/room/get_info_by_ids`（不翻页），给卡片定时轮询用；
/// 比「热度 > 0」可靠（§40：缺 f12 的房人气可以很高但并未开播）。
pub(crate) fn refresh_on_air(
    identity: &DuocaiIdentity,
    ids: &[i64],
    timeout: Duration,
) -> Result<HashMap<i64, bool>, KiwiError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut client = DuoCaiRoomClient::open(identity, timeout)?;
    let rooms = client.infos(ids)?;
    Ok(rooms
        .into_iter()
        .map(|r| (r.real_room_id, r.on_air))
        .collect())
}

/// 拆分图片字段：完整 http(s) 地址进 `cover`，`/` 开头进 `cover_path`（7955 取图）。
fn split_cover(raw: Option<String>) -> (Option<String>, Option<String>) {
    match raw {
        Some(s) if s.starts_with("http://") || s.starts_with("https://") => (Some(s), None),
        Some(s) if s.starts_with('/') => (None, Some(s)),
        _ => (None, None),
    }
}

fn parse_room_record(record: &[u8]) -> Option<RoomInfo> {
    let f = parse_proto(record);
    let real_room_id = zigzag(f.get(&1).and_then(PbValue::as_u64)?);
    if real_room_id <= 0 {
        return None;
    }
    let name = f
        .get(&2)
        .and_then(PbValue::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let menu_id = f.get(&3).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    // 多彩 f20 是 `/u/.../head/*.jpg` 这类私有图片 CDN 相对路径：走
    // `/images/<size>` + f20 的 kiwi 图片 TCP 通道（见 `kiwi::cover`）。
    // 少数情况下也可能是完整 http(s) 地址，原样保留。
    let f20 = f
        .get(&20)
        .and_then(PbValue::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .filter(|s| !s.trim().is_empty());
    let (cover, cover_path) = split_cover(f20);
    // `f31` 是第二张图（竖版封面/侧脸），与 f20 同目录，同样走图片通道。
    let f31 = f
        .get(&31)
        .and_then(PbValue::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .filter(|s| !s.trim().is_empty());
    let (cover2, cover2_path) = split_cover(f31);
    // `f5` 城市明文（实测「杭州市」「徐匯區」），空值给空串。
    let city = f
        .get(&5)
        .and_then(PbValue::as_bytes)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let room_type = f.get(&28).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    // f21 是平台侧人气原始值，界面热度 = f21 / 2（§35 实测对齐）。
    let viewers = f.get(&21).and_then(PbValue::as_u64).unwrap_or(0);
    let heat = viewers / 2;
    // 付费 / PK 字段（§37：f9 livePayType、f10 liveFee、f14 battleId、f15 battleInfoId）。
    let live_pay_type = f.get(&9).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    let live_fee = f.get(&10).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    let battle_id = f.get(&14).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    let battle_info_id = f.get(&15).and_then(PbValue::as_u64).unwrap_or(0) as i64;
    // `f12 == 2` 才是服务端给的在播标记；个别不在播的房直接不带 f12（实测）。
    let on_air = f.get(&12).and_then(PbValue::as_u64) == Some(2);
    Some(RoomInfo {
        real_room_id,
        menu_id,
        name,
        cover,
        cover_path,
        room_type,
        viewers,
        heat,
        live_pay_type,
        live_fee,
        battle_id,
        battle_info_id,
        on_air,
        city,
        cover2,
        cover2_path,
    })
}

fn zigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

fn decode_packed_zigzag(buf: &[u8]) -> Vec<i64> {
    let mut out = Vec::new();
    let mut value = 0u64;
    let mut shift = 0u32;
    for &b in buf {
        value |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            out.push(zigzag(value));
            value = 0;
            shift = 0;
        } else {
            shift += 7;
            if shift > 63 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn zigzag_roundtrip() {
        assert_eq!(zigzag(0), 0);
        assert_eq!(zigzag(1), -1);
        assert_eq!(zigzag(2), 1);
        assert_eq!(zigzag(1480511816), 740255908);
    }

    #[test]
    fn packed_ids_decode() {
        let mut packed = Vec::new();
        packed.extend_from_slice(&varint(1480511816));
        packed.extend_from_slice(&varint(2));
        assert_eq!(decode_packed_zigzag(&packed), vec![740255908, 1]);
    }

    #[test]
    fn room_record_fields() {
        let mut rec = pb_int(1, 1480511816);
        rec.extend_from_slice(&pb_string(2, "主播A"));
        rec.extend_from_slice(&pb_int(3, 6));
        rec.extend_from_slice(&pb_string(20, "https://x/a.jpg"));
        rec.extend_from_slice(&pb_int(21, 812));
        rec.extend_from_slice(&pb_int(28, 2));
        let room = parse_room_record(&rec).expect("room");
        assert_eq!(room.real_room_id, 740255908);
        assert_eq!(room.menu_id, 6);
        assert_eq!(room.name, "主播A");
        assert!(room.is_live());
        assert_eq!(room.viewers, 812);
        assert_eq!(room.heat, 406);
        assert_eq!(room.cover.as_deref(), Some("https://x/a.jpg"));
        assert_eq!(room.cover_path, None);
    }

    #[test]
    fn room_record_keeps_private_cover_path() {
        let mut rec = pb_int(1, 2);
        rec.extend_from_slice(&pb_string(20, "/u/1672/4815/28/head/x.jpg"));
        rec.extend_from_slice(&pb_int(21, 17700));
        rec.extend_from_slice(&pb_int(28, 2));
        let room = parse_room_record(&rec).expect("room");
        assert_eq!(room.cover, None);
        assert_eq!(
            room.cover_path.as_deref(),
            Some("/u/1672/4815/28/head/x.jpg")
        );
        assert_eq!(room.heat, 8850);
    }

    #[test]
    fn room_record_detects_paid_and_pk() {
        // 付费房：f9=4（按分钟）、f10=20 → 展示价 10。
        let mut paid = pb_int(1, 2);
        paid.extend_from_slice(&pb_int(9, 4));
        paid.extend_from_slice(&pb_int(10, 20));
        paid.extend_from_slice(&pb_int(28, 2));
        let room = parse_room_record(&paid).expect("room");
        assert!(room.is_paid());
        assert_eq!(room.price(), 10);
        assert_eq!(room.pay_unit(), "minute");
        assert!(!room.in_pk());

        // 付费房：f9=2（按场）、f10=78 → 展示价 39。
        let mut seat = pb_int(1, 2);
        seat.extend_from_slice(&pb_int(9, 2));
        seat.extend_from_slice(&pb_int(10, 78));
        seat.extend_from_slice(&pb_int(28, 2));
        let room = parse_room_record(&seat).expect("room");
        assert_eq!(room.price(), 39);
        assert_eq!(room.pay_unit(), "session");

        // PK 房：f14 battleId 非 0。
        let mut pk = pb_int(1, 2);
        pk.extend_from_slice(&pb_int(14, 872253768));
        pk.extend_from_slice(&pb_int(28, 2));
        let room = parse_room_record(&pk).expect("room");
        assert!(room.in_pk());
        assert!(!room.is_paid());
    }

    #[test]
    fn online_hint_uses_f12_on_air() {
        let base = RoomInfo {
            real_room_id: 1,
            menu_id: 6,
            name: "x".into(),
            cover: None,
            cover_path: None,
            room_type: 2,
            viewers: 812,
            heat: 406,
            live_pay_type: 0,
            live_fee: 0,
            battle_id: 0,
            battle_info_id: 0,
            on_air: true,
            city: "杭州市".into(),
            cover2: None,
            cover2_path: None,
        };
        assert!(base.online_hint());
        assert!(base.is_on_air());
        assert!(!base.is_paid());
        assert!(!base.in_pk());
        // 缺 f12（或 f12 != 2）→ 不在播，这才是真值，和人气管无关。
        let off = RoomInfo {
            on_air: false,
            ..base.clone()
        };
        assert!(!off.online_hint());
        assert!(off.is_live(), "f28==2 仍是真人房型");
        // 游戏房（f28==6）即便 f12==2 也不是真人直播。
        let game = RoomInfo {
            room_type: 6,
            ..base.clone()
        };
        assert!(!game.online_hint());
        assert!(game.on_air && !game.is_on_air());
    }

    #[test]
    fn channels_match_reference() {
        assert_eq!(LIVE_CHANNELS.len(), 7);
        assert_eq!(LIVE_CHANNELS[0], (6, "热门"));
        assert_eq!(LIVE_CHANNELS[6], (210, "音乐"));
        assert_eq!(DEFAULT_MENU, 6);
    }

    /// 搜索结果合成：只有昵称/头像时 room_type=0（前端标「未开播」），头像按相对路径处理。
    #[test]
    fn search_only_marks_non_live() {
        let hit = SearchHit {
            id: 42,
            name: "主播B".into(),
            avatar: "/u/1/head/a.jpg".into(),
        };
        let room = search_only(&hit);
        assert_eq!(room.real_room_id, 42);
        assert!(!room.is_live());
        assert_eq!(room.cover_path.as_deref(), Some("/u/1/head/a.jpg"));
        assert_eq!(room.cover, None);

        let full = search_only(&SearchHit {
            id: 43,
            name: "主播C".into(),
            avatar: "https://x/a.jpg".into(),
        });
        assert_eq!(full.cover.as_deref(), Some("https://x/a.jpg"));
        assert_eq!(full.cover_path, None);

        // 空头像 → 两个都为空。
        let none = search_only(&SearchHit {
            id: 44,
            name: "主播D".into(),
            avatar: String::new(),
        });
        assert!(none.cover.is_none() && none.cover_path.is_none());
    }
}
