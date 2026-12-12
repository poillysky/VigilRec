//! Pandatv 适配器（`pandalive.co.kr`，原 WinkTV）。
//!
//! 主参考：
//! - `refs/yt-dlp-master/yt_dlp/extractor/pandatv.py`
//! - `refs/streamlink-master/src/streamlink/plugins/pandalive.py`
//! - `refs/streamget-main/streamget/platforms/pandatv/live_stream.py`
//!
//! WinkTV 于 2025-06-02 停服并入 Pandatv，接口路径不变，只换域名：
//! 1. `POST https://api.pandalive.co.kr/v1/member/bj`
//!    （form `userId={id}&info=media fanGrade`）→ `bjInfo`；响应含 `media` 即在播。
//! 2. `POST https://api.pandalive.co.kr/v1/live/play`
//!    （form `action=watch&userId={id}&password={pwd}&shareLinkType=`）
//!    → `PlayList.hls[0].url`（回退 `hls2` / `hls3`）。
//! 3. `errorData.code`：`castEnd`→离线；`needAdult`/`needLogin`→需登录；
//!    `needPw`/`wrongPw`→私密；`needCoinPurchase`/`needUnlimitItem`→付费（`ticket`，
//!    扣币房另置 `POINT`）。响应里没有 `media` 即没流（对齐 streamlink 只认
//!    `media`），判离线而不是停流。
//! 4. `GET https://api.pandalive.co.kr/v1/live?offset=&limit=` → 在线房间列表
//!    （分页字段 `page.total`，成人分类 `adt` 同样在列表里）。

use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::adapters::room_list::RoomSummary;
use crate::error::SourceError;
use crate::types::{
    HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags, ProxyLeg, RoomRef, StreamPlan,
    VariantPolicy,
};

/// Pandatv 适配器。
pub struct PandaTv;

/// 出厂入口域名（`platforms_cfg.pandatv.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://www.pandalive.co.kr";
/// 接口域名（参考实现写死，不随入口域名变化）。
const API: &str = "https://api.pandalive.co.kr";

fn host(ctx: &AdapterCtx) -> String {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("host"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| HOST_DEFAULT.to_string())
}

/// 从 URL 或裸 id 取 userId；同时返回 `pwd` 查询参数。
///
/// 支持 `https://www.pandalive.co.kr/play/{id}`、移动端子域、
/// 旧式 `/live/play/{id}` 与裸用户名。
fn room_id(url: &str) -> Result<(String, String), SourceError> {
    let u = url.trim();
    if u.is_empty() {
        return Err(SourceError::Unsupported("pandatv 房间为空".into()));
    }
    let (head, query) = u.split_once('?').unwrap_or((u, ""));
    let head = head.trim_end_matches('/');
    let id = if head.contains('/') {
        head.split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or("")
            .to_string()
    } else {
        head.to_string()
    };
    if id.is_empty() || id.eq_ignore_ascii_case("play") {
        return Err(SourceError::Unsupported(format!(
            "无法解析 pandatv 用户 id: {url}"
        )));
    }
    let pwd = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "pwd")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    Ok((id, pwd))
}

/// 进程内登录态（`Set-Cookie` 拼接）。配置里直接填 `cookie` 时优先用配置值；
/// 否则用 `username`/`password` 调 `/v1/member/login` 自动登录一次并复用。
static PD_SESSION: std::sync::OnceLock<tokio::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn session_cell() -> &'static tokio::sync::Mutex<Option<String>> {
    PD_SESSION.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// 登录（对齐 GitHub `GaHyeonDev/pandatvjs`：表单 `id/pw/idSave=Y`，移动端 Origin）。
async fn login(ctx: &AdapterCtx, id: &str, pw: &str) -> Result<String, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let headers = vec![
        ("origin".into(), "https://m.pandalive.co.kr".into()),
        ("referer".into(), "https://m.pandalive.co.kr/".into()),
        ("accept".into(), "application/json, text/plain, */*".into()),
        (
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
        (
            "user-agent".into(),
            "Mozilla/5.0 (iPhone; CPU iPhone OS 16_6 like Mac OS X) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/16.6 Mobile/15E148 Safari/604.1"
                .into(),
        ),
    ];
    let body = vigilrec_net::form_encode(&[("id", id), ("pw", pw), ("idSave", "Y")]);
    let resp = http
        .post(&format!("{API}/v1/member/login"), &headers, body)
        .await?;
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Auth(format!(
            "pandatv 登录 HTTP {}",
            resp.status
        )));
    }
    let ok = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|j| j.get("result").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    if !ok {
        return Err(SourceError::Auth(
            "pandatv 登录失败（账号或密码错误）".into(),
        ));
    }
    // 多个 Set-Cookie 逐条取 `k=v`，拼成 Cookie 头。
    let mut jar = Vec::new();
    for (k, v) in &resp.headers {
        if k.eq_ignore_ascii_case("set-cookie") {
            if let Some(pair) = v.split(';').next() {
                let pair = pair.trim();
                if pair.contains('=') {
                    jar.push(pair.to_string());
                }
            }
        }
    }
    if jar.is_empty() {
        return Err(SourceError::Auth("pandatv 登录未返回 Cookie".into()));
    }
    Ok(jar.join("; "))
}

/// 取当前会话 Cookie：配置 `cookie` > 进程内登录缓存 > 自动登录。
async fn session_cookie(ctx: &AdapterCtx) -> Option<String> {
    let pc = ctx.platform_cfg()?;
    if !pc.cookie.trim().is_empty() {
        return Some(pc.cookie.clone());
    }
    if pc.username.trim().is_empty() || pc.password.is_empty() {
        return None;
    }
    let cell = session_cell();
    let mut guard = cell.lock().await;
    if let Some(c) = guard.as_ref() {
        return Some(c.clone());
    }
    match login(ctx, pc.username.trim(), &pc.password).await {
        Ok(c) => {
            *guard = Some(c.clone());
            Some(c)
        }
        // 登录失败不阻断匿名列表/探测，按未登录继续。
        Err(_) => None,
    }
}

/// 接口请求头。`referer` 缺省用根域，`live/play` 传房间页
/// （streamlink `pandalive.py` 传 `Referer: self.url`）。
async fn pd_headers(ctx: &AdapterCtx, referer: Option<&str>) -> Vec<(String, String)> {
    let host = host(ctx);
    let referer = referer
        .map(str::to_string)
        .unwrap_or_else(|| format!("{host}/"));
    let mut h = vec![
        ("referer".into(), referer),
        ("origin".into(), host),
        ("accept".into(), "application/json, text/plain, */*".into()),
    ];
    if let Some(pc) = ctx.platform_cfg() {
        if !pc.language.is_empty() {
            h.push(("accept-language".into(), pc.language.clone()));
        }
    }
    if let Some(cookie) = session_cookie(ctx).await {
        h.push(("cookie".into(), cookie));
    }
    h
}

async fn post_form(
    ctx: &AdapterCtx,
    url: &str,
    referer: Option<&str>,
    params: &[(&str, &str)],
) -> Result<vigilrec_net::HttpResponse, SourceError> {
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let mut headers = pd_headers(ctx, referer).await;
    headers.push((
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    ));
    let body = vigilrec_net::form_encode(params);
    Ok(http.post(url, &headers, body).await?)
}

/// 档位策略：`extra.preferred_resolution` 非 0 时取最接近该短边的变体，
/// 否则最高带宽（同 streamget `get_play_url_list` 按 BANDWIDTH 降序取 OD）。
fn variant_policy(ctx: &AdapterCtx) -> VariantPolicy {
    ctx.platform_cfg()
        .and_then(|c| c.extra.get("preferred_resolution"))
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|h| *h > 0)
        .map(VariantPolicy::MaxHeight)
        .unwrap_or(VariantPolicy::HighestBitrate)
}

/// `errorData.code` → 语义态。
///
/// 付费房（`needCoinPurchase`/`needUnlimitItem`）归 `Ticket`：yt-dlp 把两者当两个
/// 不同的「付费才能看」错误，与密码房（`needPw`/`wrongPw`）语义不同，混成 `Private`
/// 会让用户去查密码。本机没有购买凭据，`Ticket` 同样不会开录。
fn status_for_error(code: &str) -> Option<LiveStatus> {
    match code.trim() {
        "castEnd" => Some(LiveStatus::Offline),
        "needAdult" | "needLogin" => Some(LiveStatus::AuthRequired),
        "needPw" | "wrongPw" => Some(LiveStatus::Private),
        "needCoinPurchase" | "needUnlimitItem" => Some(LiveStatus::Ticket),
        // 代理/机房 IP 被风控时 `live/play` 返回 403 + `errorData.code=block`。
        "block" => Some(LiveStatus::Restricted),
        _ => None,
    }
}

/// 从 `PlayList` 里按 `hls` → `hls2` → `hls3` 取第一条非空地址。
fn pick_hls(play: &serde_json::Value) -> Option<&str> {
    for key in ["hls", "hls2", "hls3"] {
        let url = play
            .get("PlayList")
            .and_then(|p| p.get(key))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(url) = url {
            return Some(url);
        }
    }
    None
}

/// 列表缓存项：保留上游 `category`（ind/music/…/adt）与 `newBjYN`，供分类筛选。
#[derive(Clone)]
struct PdRoom {
    room: RoomSummary,
    category: String,
    is_new: bool,
    is_adult: bool,
}

type ListCache = tokio::sync::Mutex<Option<(Instant, Vec<PdRoom>)>>;
static LIST_CACHE: std::sync::OnceLock<ListCache> = std::sync::OnceLock::new();
const LIST_TTL: Duration = Duration::from_secs(60);

/// 解析 `/v1/live` 一页：返回 `(房间, total)`。
fn parse_live_list(j: &serde_json::Value, base: &str) -> (Vec<PdRoom>, u64) {
    let total = crate::jsonx::as_i64(j.pointer("/page/total"))
        .unwrap_or(0)
        .max(0) as u64;
    let mut out = Vec::new();
    let Some(list) = j.get("list").and_then(|v| v.as_array()) else {
        return (out, total);
    };
    for item in list {
        let id = item
            .get("userId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if id.is_empty() {
            continue;
        }
        if item.get("isLive").and_then(|v| v.as_bool()) == Some(false) {
            continue;
        }
        let name = item
            .get("userNick")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let cover = ["thumbUrl", "ivsThumbnail", "userImg"]
            .into_iter()
            .filter_map(|k| item.get(k).and_then(|v| v.as_str()))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(ToString::to_string);
        let private = item.get("isPw").and_then(|v| v.as_bool()) == Some(true);
        out.push(PdRoom {
            category: item
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase(),
            is_new: item.get("newBjYN").and_then(|v| v.as_str()) == Some("Y"),
            is_adult: item.get("isAdult").and_then(|v| v.as_bool()) == Some(true),
            room: RoomSummary {
                id: id.to_string(),
                name: name.to_string(),
                title: item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                cover,
                url: format!("{base}/play/{id}"),
                viewers: crate::jsonx::as_i64(item.get("user")).unwrap_or(0).max(0) as u64,
                status: if private { "private" } else { "public" }.to_string(),
                online: true,
            },
        });
    }
    (out, total)
}

async fn fetch_live_page(
    ctx: &AdapterCtx,
    offset: u32,
    limit: u32,
) -> Result<serde_json::Value, SourceError> {
    // `adultShowAdModeYN=Y` 对齐 SODALive-Monitor：成人认证账号（Cookie）才会
    // 返回 19+ 房；匿名态与不加参数完全一致（实测顺序与结果相同）。
    let url = format!("{API}/v1/live?adultShowAdModeYN=Y&offset={offset}&limit={limit}");
    let http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
    let headers = pd_headers(ctx, None).await;
    let resp = http.get(&url, &headers).await?;
    if resp.status == 429 {
        return Err(SourceError::RateLimited {
            message: "pandatv 列表 429".into(),
            retry_after: None,
        });
    }
    if !(200..300).contains(&resp.status) {
        return Err(SourceError::Upstream(format!(
            "pandatv 列表 HTTP {}",
            resp.status
        )));
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| SourceError::Upstream(format!("pandatv 列表解析失败: {e}")))
}

async fn fetch_all_rooms(ctx: &AdapterCtx) -> Result<Vec<PdRoom>, SourceError> {
    let cache = LIST_CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    {
        let guard = cache.lock().await;
        if let Some((at, rooms)) = guard.as_ref() {
            if at.elapsed() < LIST_TTL {
                return Ok(rooms.clone());
            }
        }
    }
    let base = host(ctx);
    let mut out = Vec::new();
    let mut cur = 0u32;
    // 上游单页上限 60；全站约 300 条，上限 12 页防止异常上游死循环。
    for _ in 0..12 {
        let j = fetch_live_page(ctx, cur, 60).await?;
        let (rooms, t) = parse_live_list(&j, &base);
        if rooms.is_empty() {
            break;
        }
        let n = rooms.len() as u32;
        out.extend(rooms);
        cur += n;
        if cur >= t as u32 {
            break;
        }
    }
    *cache.lock().await = Some((vigilrec_config::clock::mono(), out.clone()));
    Ok(out)
}

impl PandaTv {
    /// 在线房间列表（全量本地筛选后分页）。
    ///
    /// 上游 `/v1/live` 不接受 category 参数，但列表项自带 `category`
    /// （ind/music/talk/game/shop/sports/adt/etc）与 `newBjYN`，故按全量本地筛选；
    /// `tab` 取值：`all` / 上述 category / `new` 新人。
    pub async fn list_rooms(
        ctx: &AdapterCtx,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<RoomSummary>, u64), SourceError> {
        let tab = tab.trim().to_ascii_lowercase();
        if !matches!(
            tab.as_str(),
            "all" | "adt" | "ind" | "music" | "talk" | "game" | "shop" | "sports" | "etc" | "new"
        ) {
            return Err(SourceError::Unsupported(format!(
                "未知 pandatv 分类: {tab}（可用: all/adt/ind/music/talk/game/shop/sports/etc/new）"
            )));
        }
        let all = fetch_all_rooms(ctx).await?;
        let all: Vec<RoomSummary> = all
            .into_iter()
            .filter(|r| match tab.as_str() {
                "all" => true,
                // 成人：上游 `category=adt` 或 `isAdult=true`。参考实现里成人房
                // 靠成人认证 Cookie 才可见（yt-dlp/streamget 均把 `needAdult`
                // 映射为需登录），匿名态主站只返回少量 adt 房。
                "adt" => r.is_adult || r.category == "adt",
                "new" => r.is_new,
                _ => r.category == tab,
            })
            .map(|r| r.room)
            .collect();
        let total = all.len() as u64;
        let start = (offset as usize).min(all.len());
        let end = start.saturating_add(limit as usize).min(all.len());
        Ok((all[start..end].to_vec(), total))
    }
}

#[async_trait]
impl SourceAdapter for PandaTv {
    fn name(&self) -> &'static str {
        "pandatv"
    }

    fn matches(&self, url: &str) -> bool {
        url.to_ascii_lowercase().contains("pandalive.co.kr")
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let (id, pwd) = room_id(room.url)?;
        // `live/play` 的 `Referer` 用房间页（对齐 streamlink `pandalive.py`）。
        let page = format!("{}/play/{id}", host(ctx));
        let info = post_form(
            ctx,
            &format!("{API}/v1/member/bj"),
            None,
            &[("userId", &id), ("info", "media fanGrade")],
        )
        .await?;
        if info.status == 403 {
            let mut flags = ProbeFlags::NONE;
            flags.insert(ProbeFlags::RESTRICTED);
            return Ok(Probe {
                status: LiveStatus::Restricted,
                raw_status: Some("403".into()),
                flags,
                title: String::new(),
                streamer: id,
                cover: None,
                opaque: None,
            });
        }
        if info.status == 429 {
            return Err(SourceError::RateLimited {
                message: "pandatv member/bj 429".into(),
                retry_after: None,
            });
        }
        if !(200..300).contains(&info.status) {
            return Ok(Probe::offline(id, LiveStatus::Unknown));
        }
        let info_json: serde_json::Value = serde_json::from_slice(&info.body)
            .map_err(|e| SourceError::Upstream(format!("pandatv member/bj 解析失败: {e}")))?;
        let Some(bj) = info_json.get("bjInfo") else {
            // 精确业务失败：`{"result":false,"message":"유저 정보가 없습니다."}`。
            // 别的失败（无 result 字段）仍落 unknown，避免网络抽风误删房间。
            let status = if info_json.get("result").and_then(|v| v.as_bool()) == Some(false) {
                LiveStatus::NotFound
            } else {
                LiveStatus::Unknown
            };
            return Ok(Probe::offline(id, status));
        };
        let nick = bj
            .get("nick")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let live = info_json.get("media").is_some();
        if !live {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        }

        let play = post_form(
            ctx,
            &format!("{API}/v1/live/play"),
            Some(&page),
            &[
                ("action", "watch"),
                ("userId", &id),
                ("password", &pwd),
                ("shareLinkType", ""),
            ],
        )
        .await?;
        if play.status == 403 || String::from_utf8_lossy(&play.body).contains("403: Forbidden") {
            let mut flags = ProbeFlags::NONE;
            flags.insert(ProbeFlags::RESTRICTED);
            return Ok(Probe {
                status: LiveStatus::Restricted,
                raw_status: Some("403".into()),
                flags,
                title: String::new(),
                streamer: if nick.is_empty() { id } else { nick },
                cover: None,
                opaque: None,
            });
        }
        // `live/play` 的业务错误统一走 400，必须解析响应体而不是按状态码丢弃。
        if !(200..300).contains(&play.status) && play.status != 400 {
            return Ok(Probe::offline(id, LiveStatus::Unknown));
        }
        let play_json: serde_json::Value = serde_json::from_slice(&play.body)
            .map_err(|e| SourceError::Upstream(format!("pandatv live/play 解析失败: {e}")))?;
        if let Some(err) = play_json.get("errorData") {
            let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("");
            // `needLogin` 说明会话过期：清掉缓存，下一轮用 username/password 重登。
            // `needAdult` 是账号未成人认证，重登也没用，不能清（否则每轮都打登录）。
            if code == "needLogin" {
                *session_cell().lock().await = None;
            }
            let status = status_for_error(code).unwrap_or(LiveStatus::Unknown);
            // 扣币房细分：`needCoinPurchase` 是积分观看，`needUnlimitItem` 是门票道具
            // （同 fc2 `login_only>0` 的 POINT 口径）。
            let mut flags = ProbeFlags::NONE;
            if code == "needCoinPurchase" {
                flags.insert(ProbeFlags::POINT);
            }
            return Ok(Probe {
                status,
                raw_status: Some(code.to_string()),
                flags,
                title: String::new(),
                streamer: if nick.is_empty() { id } else { nick },
                cover: None,
                opaque: None,
            });
        }
        // 没有 `media` 就是没流：streamlink 只认 `media`（`result`/`media` 缺失即放弃），
        // streamget 也只用 `member/bj` 的 `media` 键。多半是两次请求间隙刚下播。
        let Some(media) = play_json.get("media") else {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        };
        if media.get("isLive").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(Probe::offline(id, LiveStatus::Offline));
        }
        if media.get("isPw").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(Probe::offline(id, LiveStatus::Private));
        }
        // `media` 在但三级清单全空 = 平台报在播却给不出地址（在线·停流）。
        let url = pick_hls(&play_json).unwrap_or_default().to_string();
        if url.is_empty() {
            return Ok(Probe::offline(id, LiveStatus::Stalled));
        }
        let title = media
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let streamer = media
            .get("userNick")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if nick.is_empty() {
                    id.clone()
                } else {
                    nick.clone()
                }
            });
        let cover = media
            .get("ivsThumbnail")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some("media".into()),
            flags: ProbeFlags::NONE,
            title,
            streamer,
            cover,
            opaque: Some(ProbeData(serde_json::json!({ "url": url, "user_id": id }))),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let data = probe
            .opaque
            .as_ref()
            .ok_or_else(|| SourceError::Upstream("pandatv probe 缺少 opaque".into()))?;
        let url = data
            .0
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if url.is_empty() {
            return Err(SourceError::Unknown("pandatv 无播放地址".into()));
        }
        let host = host(ctx);
        let user_id = data
            .0
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let referer = if user_id.is_empty() {
            format!("{host}/")
        } else {
            format!("{host}/play/{user_id}")
        };
        Ok(StreamPlan::Hls(HlsPlan {
            url: url.to_string(),
            alternates: Vec::new(),
            headers: vec![("referer".into(), referer), ("origin".into(), host)],
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: variant_policy(ctx),
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_room_id_and_password() {
        assert_eq!(room_id("alice").unwrap(), ("alice".into(), "".into()));
        assert_eq!(
            room_id("https://www.pandalive.co.kr/play/bebenim").unwrap(),
            ("bebenim".into(), "".into())
        );
        assert_eq!(
            room_id("https://m.pandalive.co.kr/play/bebenim?pwd=1234").unwrap(),
            ("bebenim".into(), "1234".into())
        );
        assert_eq!(
            room_id("https://www.pandalive.co.kr/live/play/bebenim/").unwrap(),
            ("bebenim".into(), "".into())
        );
        // 语言前缀子域（streamlink `pandalive.py` 的 `(?:\w+\.)?pandalive\.co\.kr/(?:\w+/)?play/`）。
        assert_eq!(
            room_id("https://w2.pandalive.co.kr/en/play/bebenim").unwrap(),
            ("bebenim".into(), "".into())
        );
        assert!(room_id("").is_err());
    }

    #[test]
    fn maps_known_error_codes() {
        assert_eq!(status_for_error("castEnd"), Some(LiveStatus::Offline));
        assert_eq!(
            status_for_error("needAdult"),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(
            status_for_error("needLogin"),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(status_for_error("needPw"), Some(LiveStatus::Private));
        assert_eq!(status_for_error("wrongPw"), Some(LiveStatus::Private));
        // 付费场不是私密：yt-dlp 把它们当两个独立的「需要付费」错误。
        assert_eq!(
            status_for_error("needCoinPurchase"),
            Some(LiveStatus::Ticket)
        );
        assert_eq!(
            status_for_error("needUnlimitItem"),
            Some(LiveStatus::Ticket)
        );
        assert_eq!(status_for_error("block"), Some(LiveStatus::Restricted));
        assert_eq!(status_for_error("other"), None);
    }

    #[test]
    fn picks_hls_with_fallback() {
        let j = serde_json::json!({
            "PlayList": {
                "hls2": [{ "url": "https://cdn.example/master.m3u8" }]
            }
        });
        assert_eq!(pick_hls(&j), Some("https://cdn.example/master.m3u8"));
        assert_eq!(pick_hls(&serde_json::json!({})), None);
    }

    #[test]
    fn parses_live_list() {
        let j = serde_json::json!({
            "list": [{
                "userId": "bebenim",
                "userNick": "릴리",
                "title": "test",
                "thumbUrl": "https://cdn.example/t.jpg",
                "user": 12,
                "isPw": true,
                "isLive": true
            }],
            "page": { "total": 319 }
        });
        let (rooms, total) = parse_live_list(&j, "https://www.pandalive.co.kr");
        assert_eq!(total, 319);
        assert_eq!(rooms.len(), 1);
        assert_eq!(
            rooms[0].room.url,
            "https://www.pandalive.co.kr/play/bebenim"
        );
        assert_eq!(rooms[0].room.status, "private");
        assert_eq!(rooms[0].room.viewers, 12);
    }
}
