//! douyin 适配器（对齐 06§6.1）。
//!
//! 主参考：refs/streamget/streamget/platforms/douyin/{live_stream.py,ab_sign.py,utils.py}
//! （第三方标准实现；girlcams douyin.go 不作参考）。
//! 走 webcast/room/web/enter 接口，需 a_bogus 签名（见 douyin_abogus.rs，逐字节对齐 streamget）+ ttwid Cookie。
//! 输出 HLS：ORIGIN 最高档置首 + hls_pull_url_map 各档，按 streamget 方案可达性校验降档。

use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{
    FlvPlan, HlsKeys, HlsPlan, Probe, ProbeData, ProxyLeg, RoomRef, StreamPlan, VariantPolicy,
};

/// 从浏览器 UA 提取抖音 web 查询参数需要的
/// `(browser_platform, browser_name, browser_version)`。
///
/// 必须与 `ctx.browser_ua()`（即 `net.browser_profile` 的 wreq 模拟档 UA）同源：
/// `a_bogus` 签名、`browser_version` 参数与真实请求头 UA 三者一致，避免 UA/指纹
/// 互相矛盾被风控。默认 Chrome149 档会得到 `("Win32", "Chrome", "149.0.0.0")`。
fn browser_params_from_ua(ua: &str) -> (&'static str, &'static str, String) {
    let platform = if ua.contains("Windows") {
        "Win32"
    } else if ua.contains("Macintosh") {
        "MacIntel"
    } else if ua.contains("Android") {
        "Linux armv81"
    } else if ua.contains("Linux") {
        "Linux x86_64"
    } else {
        "Win32"
    };
    if let Some(v) = ua_token_version(ua, "Chrome/") {
        (platform, "Chrome", v)
    } else if let Some(v) = ua_token_version(ua, "Firefox/") {
        (platform, "Firefox", v)
    } else if let Some(v) = ua_token_version(ua, "Version/") {
        (platform, "Safari", v)
    } else {
        (platform, "Chrome", "149.0.0.0".to_string())
    }
}

/// 取 UA 中 `key` 后连续的数字/点号版本串（如 `Chrome/149.0.0.0` → `149.0.0.0`）。
fn ua_token_version(ua: &str, key: &str) -> Option<String> {
    let start = ua.find(key)? + key.len();
    let v: String = ua[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    (!v.is_empty()).then_some(v)
}

/// 抖音适配器。
pub struct Douyin;

fn user_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    // web_rid 允许 `.`：`xiaoxiaorichang.` 和 `xiaoxiaorichang` 是两个不同主播，
    // 截掉尾点会解析到别人；只取 `/` 后的路径段，遇 `?` `#` `/` 停。
    RE.get_or_init(|| Regex::new(r"live\.douyin\.com/([^/?#]+)").expect("regex"))
}

/// 主页 HTML 里的唯一号（对齐 `refs/DouyinLiveRecorder-main/src/room.py::get_unique_id`）。
///
/// 抖音网页版主页是 `"uniqueId"`，`iesdouyin.com/share/user/` 分享页是
/// `"unique_id"`（refs 用的就是后者），两种键都要认。
fn unique_id_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""unique_?[Ii]d":"([^"]+)""#).expect("regex"))
}

/// 最多跟随几跳重定向（分享短链常见 1–2 跳；给 3 跳留余量，防止环跳死循环）。
const MAX_REDIRECTS: usize = 3;

/// 抖音房间入口：链接最终落到哪条通道。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    /// 网页通道（`live.douyin.com/{rid}`）。
    Web(String),
    /// APP 通道（`webcast.amemv.com/webcast/room/reflow/info/`）。
    ///
    /// 分享短链落到 `reflow/` 时只有这两个 ID，没有 web rid：这类房间（VR/游戏等
    /// 电脑端不支持的类型）**只能**走 APP 接口，不能先打 web `enter`。
    App { room_id: String, sec_uid: String },
}

/// URL 拆分：`(host 小写, path)`，path 至少是 `/`。
///
/// 只做纯字符串定位（不引进 `url` crate）：调用方都是短链/主页这类已经拿到的
/// 绝对 URL，需要的是「host 是不是 douyin.com」「path 是不是 /user/ 开头」。
fn split_host_path(url: &str) -> Option<(String, String)> {
    let after_scheme = url.trim().split_once("://").map(|x| x.1).unwrap_or("");
    if after_scheme.is_empty() {
        return None;
    }
    let mut parts = after_scheme.splitn(2, ['/', '?', '#']);
    let authority = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = hostport
        .split(':')
        .next()
        .unwrap_or(hostport)
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let path = rest.split(['?', '#']).next().unwrap_or("");
    Some((host, format!("/{path}")))
}

/// 是否为「主播主页」链接。
///
/// 两种真实形态：网页版 `douyin.com/user/{sec_uid}`，以及分享短链跳转后的
/// `iesdouyin.com/share/user/{sec_uid}`（refs `get_unique_id` 抓的就是后者）。
fn is_profile_url(url: &str) -> bool {
    let Some((host, path)) = split_host_path(url) else {
        return false;
    };
    let douyin = host == "douyin.com" || host.ends_with(".douyin.com");
    let share = host == "iesdouyin.com" || host.ends_with(".iesdouyin.com");
    (douyin && path.starts_with("/user/")) || (share && path.starts_with("/share/user/"))
}

/// 相对 `Location` → 绝对 URL（用当前 URL 的 origin 拼）。
fn absolute_url(base: &str, location: &str) -> String {
    let loc = location.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    let after_scheme = base.trim().split_once("://");
    let Some((scheme, rest)) = after_scheme else {
        return loc.to_string();
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if loc.starts_with('/') {
        format!("{scheme}://{host}{loc}")
    } else {
        format!("{scheme}://{host}/{loc}")
    }
}

/// 百分号解码（只用于 query 参数值，非法转义按原样保留）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 取 query 中某个参数（已 URL 解码）。
fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

/// 从跟随后的最终 URL 判定入口（纯函数，便于单测）。
///
/// 对齐 `refs/DouyinLiveRecorder-main/src/room.py:52-100`：
/// - 含 `reflow/` → APP 通道（query 里的 `room_id` + `sec_user_id`）；
/// - `live.douyin.com/{rid}` → web 通道；
/// - `douyin.com/user/...` 主页 → `None`（要再抓一次 HTML 取 `uniqueId`）。
fn entry_from_url(url: &str) -> Option<Entry> {
    let u = url.trim();
    if u.contains("reflow/") {
        let room_id = query_param(u, "room_id").filter(|s| !s.is_empty());
        let sec_uid = query_param(u, "sec_user_id").filter(|s| !s.is_empty());
        if let (Some(room_id), Some(sec_uid)) = (room_id, sec_uid) {
            return Some(Entry::App { room_id, sec_uid });
        }
        return None;
    }
    web_rid(u).ok().map(Entry::Web)
}

/// 是否为 `v.douyin.com` 短链（需要先跟一次重定向拿到真实 `live.douyin.com/<rid>`）。
fn is_short_link(url: &str) -> bool {
    // 取 scheme:// 之后到首个 '/' 之间的 authority，忽略 userinfo/端口。
    let after_scheme = url.trim().split_once("://").map(|x| x.1).unwrap_or("");
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    host.eq_ignore_ascii_case("v.douyin.com")
}

/// 手动跟随重定向（HTTP 客户端不自动跟随）：最多 [`MAX_REDIRECTS`] 跳。
///
/// 返回「最后一跳的 URL + 该页响应体」——主页要靠 HTML 里的 `uniqueId` 二次解析，
/// 所以顺带把 body 交回去，避免多打一次页面。
async fn follow_redirects(ctx: &AdapterCtx, start: &str) -> Result<(String, Vec<u8>), SourceError> {
    // UA 交给 wreq 模拟档（与 TLS/H2 指纹同版本），不手工覆盖。
    let headers: vigilrec_net::Headers = Vec::new();
    let browse = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
    let mut cur = start.trim().to_string();
    let mut resp = browse
        .get(&cur, &headers)
        .await
        .map_err(|e| SourceError::Upstream(format!("抖音链接解析失败: {e}")))?;
    for _ in 0..MAX_REDIRECTS {
        let Some(loc) = resp.header("location").map(str::to_string) else {
            return Ok((cur, resp.body));
        };
        cur = absolute_url(&cur, &loc);
        resp = browse
            .get(&cur, &headers)
            .await
            .map_err(|e| SourceError::Upstream(format!("抖音链接解析失败: {e}")))?;
    }
    Ok((cur, resp.body))
}

/// 解析房间入口：直播间链接/裸房间号直接走 web，短链与主页先跟随跳转再判通道。
///
/// 对齐 `refs/DouyinLiveRecorder-main/src/room.py:52-100`：短链落到 `reflow/` → APP
/// 通道（只有 APP 侧才有流）；落到直播间 → web；落到主播主页 → 抓 HTML 取
/// `uniqueId`，再按 `live.douyin.com/{unique_id}` 走 web。
async fn resolve_entry(ctx: &AdapterCtx, raw: &str) -> Result<Entry, SourceError> {
    let raw = raw.trim();
    if !is_short_link(raw) && !is_profile_url(raw) {
        return web_rid(raw).map(Entry::Web);
    }
    let (final_url, body) = follow_redirects(ctx, raw).await?;
    if let Some(entry) = entry_from_url(&final_url) {
        return Ok(entry);
    }
    if is_profile_url(&final_url) {
        let html = String::from_utf8_lossy(&body);
        if let Some(c) = unique_id_re().captures(&html) {
            if !c[1].is_empty() {
                return Ok(Entry::Web(c[1].to_string()));
            }
        }
        return Err(SourceError::Unsupported(format!(
            "抖音主页链接未取到 uniqueId，请贴直播间链接: {raw}"
        )));
    }
    Err(SourceError::Upstream(format!(
        "抖音链接未返回可解析跳转（既不是直播间也不是 reflow 分享链）: {raw}"
    )))
}

/// 进程内 ttwid 缓存（确认失效后才重取，不按时间自动换）。
///
/// 用共享件 [`vigilrec_net::WarmupCredential`]：匿名 cookie 预热不是抖音独有
/// （C4），判定/缓存/重取规则收敛到 net 层，这里只提供「怎么抓」。
/// 平台没给 ttwid 的 `expires_in`，旧实现写死 2h 到期重取属于「没确认失效就换
/// cookie」；现在只在空体 / 解析失败时 invalidate（非零 `status_code` 不算 cookie 失效）。
static TTWID: vigilrec_net::WarmupCredential = vigilrec_net::WarmupCredential::until_invalidated();

fn web_rid(url: &str) -> Result<String, SourceError> {
    let s = url.trim();
    if let Some(c) = user_re().captures(s) {
        return Ok(c[1].to_string());
    }
    let s = s.trim_start_matches('@');
    if !s.is_empty() && !s.contains(['/', ':', '?', ' ']) {
        return Ok(s.to_string());
    }
    // 用户把直播间 URL 去掉 scheme 贴进来（`xiaoxiaorichang.`、`live.douyin.com/x`）：
    // 只有带点且能按 host 解析的才当「省略 scheme 的 URL」补全再试，纯裸 ID 原样返回。
    if s.contains('.') && !s.contains(['/', ':', '?', ' ']) {
        let with_scheme = format!("https://{s}");
        if let Ok(u) = url::Url::parse(&with_scheme) {
            if let Some(host) = u.host_str() {
                let path = u.path().trim_start_matches('/');
                if host.eq_ignore_ascii_case("live.douyin.com") && !path.is_empty() {
                    return Ok(path.to_string());
                }
            }
        }
    }
    Err(SourceError::Unsupported(format!(
        "无法解析抖音房间号: {url}"
    )))
}

#[derive(Debug, Default, Deserialize)]
struct DyUrlList {
    #[serde(default)]
    url_list: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DyResp {
    #[serde(default)]
    status_code: i64,
    #[serde(default)]
    data: DyData,
}

#[derive(Debug, Default, Deserialize)]
struct DyData {
    #[serde(default)]
    data: Vec<DyRoom>,
    #[serde(default)]
    user: DyUserObj,
    /// 空 `data` 时的平台提示（如「VR 直播暂不支持」），只用于诊断日志，不参与判定。
    #[serde(default)]
    prompts: String,
    /// 空 `data` 时平台仍会下发 `enter_room_id`：当前正在直播的数字房间号。
    ///
    /// 主播改过抖音号（web_rid）后，用新抖音号打 `enter` 会得到空 `data`，
    /// 但 `enter_room_id` 指向正在播的房间；拿它再打一次 `enter` 即可拿到流。
    #[serde(default)]
    enter_room_id: String,
    /// 主播「房间级」状态（与单个场次 `data[0].status` 不同）：`2` 表示在播。
    #[serde(default)]
    room_status: i64,
}

#[derive(Debug, Default, Deserialize)]
struct DyUserObj {
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    sec_uid: String,
    #[serde(default)]
    avatar_thumb: DyUrlList,
}

#[derive(Debug, Default, Deserialize)]
struct DyRoom {
    #[serde(default)]
    status: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    user_count: i64,
    /// 房间截图（优先当封面，区别于主播头像）。
    #[serde(default)]
    cover: DyUrlList,
    #[serde(default)]
    stream_url: DyStreamUrl,
    /// 数字房间号（web 响应里通常带 `id_str`，APP `reflow/info` 通道需要）。
    #[serde(default)]
    id_str: String,
    /// 主播 owner（`sec_uid` 供 APP 通道用）。
    #[serde(default)]
    owner: DyOwner,
}

#[derive(Debug, Default, Deserialize)]
struct DyOwner {
    #[serde(default)]
    sec_uid: String,
    /// 主播昵称（APP `reflow/info` 响应的 `owner.nickname` 是唯一可用的名字来源）。
    #[serde(default)]
    nickname: String,
}

#[derive(Debug, Default, Deserialize)]
struct DyStreamUrl {
    #[serde(default)]
    live_core_sdk_data: DySdkData,
    /// 竖屏直播的档位表：`{方向: {stream_data: "..."}}`。
    ///
    /// 部分房间（尤其竖屏）**只**在这里下发拉流地址，`live_core_sdk_data` 为空。
    /// 漏掉它会把在线房间误判成无流（对齐 `refs/ihmily_streamget` 的 `pull_datas` 分支）。
    #[serde(default)]
    pull_datas: std::collections::BTreeMap<String, DyPullData>,
    #[serde(default)]
    hls_pull_url: String,
    #[serde(default)]
    hls_pull_url_map: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    flv_pull_url: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct DySdkData {
    #[serde(default)]
    pull_data: DyPullData,
}

#[derive(Debug, Default, Deserialize)]
struct DyPullData {
    #[serde(default)]
    stream_data: String,
}

impl DyStreamUrl {
    /// 所有 `stream_data` 原始串：先 `live_core_sdk_data.pull_data`，再 `pull_datas`。
    ///
    /// 竖屏房间常把档位表只放在 `pull_datas`（按方向分组）里，`live_core_sdk_data`
    /// 为空。两处都要看，否则会把在线房间判成「无拉流地址」。
    fn stream_data_strs(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        if !self.live_core_sdk_data.pull_data.stream_data.is_empty() {
            out.push(&self.live_core_sdk_data.pull_data.stream_data);
        }
        for pd in self.pull_datas.values() {
            if !pd.stream_data.is_empty() {
                out.push(&pd.stream_data);
            }
        }
        out
    }

    /// 是否存在任一拉流地址（含 `pull_datas` 与老字段）。
    fn has_any_pull(&self) -> bool {
        !self.stream_data_strs().is_empty()
            || !self.flv_pull_url.is_empty()
            || !self.hls_pull_url_map.is_empty()
            || !self.hls_pull_url.is_empty()
    }
}

/// `live_core_sdk_data.pull_data.stream_data` 解析后的档位表。
///
/// `data` 下每个 key 是一个档位（`origin` / `FULL_HD1` / `HD1` / `SD1` / `SD2`…），
/// 不是固定字段——平台随时可能加档，写死成结构体会让新档位静默丢失。
#[derive(Debug, Deserialize)]
struct DyStreamData {
    data: std::collections::BTreeMap<String, serde_json::Value>,
}

/// 一个档位（对齐 `refs/streamget/.../douyin/live_stream.py:38-64` 的 `sort_streams_by_bitrate`）。
#[derive(Debug, Clone)]
struct DyVariant {
    /// 档位名（`origin` / `HD1`…），仅用于日志。
    name: String,
    /// `sdk_params.vbitrate`，排序依据。
    bitrate: i64,
    /// FLV 地址（可能为空；与 hls 至少一个非空才入列表）。
    flv: String,
    /// HLS 地址（可能为空）。
    hls: String,
    /// `sdk_params.VCodec`（`h264` / `h265`），origin 拼 URL 时要用。
    codec: String,
}

impl DyStreamData {
    /// 按码率降序的档位列表。
    ///
    /// **必须显式按 `vbitrate` 排，不能依赖 key 的字母序**：`hls_pull_url_map` 是
    /// `BTreeMap`，字母序对 `FULL_HD1`/`HD1`/`SD1` 恰好与码率同向，但出现
    /// `UHD1` 或平台改档位命名后就会错开——那时选「高清」会静默拿到别的档。
    /// 参考实现也是读 `vbitrate` 显式排序，不是靠命名。
    fn variants_desc(&self) -> Vec<DyVariant> {
        let mut out: Vec<DyVariant> = Vec::new();
        for (name, entry) in &self.data {
            // 跳过 `dash` 这类没有 `main` 的兄弟节点。
            let Some(main) = entry.get("main") else {
                continue;
            };
            let hls = main.get("hls").and_then(|v| v.as_str()).unwrap_or("");
            let flv = main.get("flv").and_then(|v| v.as_str()).unwrap_or("");
            // FLV 与 HLS 都没有的档位不入列表。
            if hls.is_empty() && flv.is_empty() {
                continue;
            }
            // `sdk_params` 是**内嵌的 JSON 字符串**，不是对象。
            let bitrate = main
                .get("sdk_params")
                .and_then(|v| v.as_str())
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .and_then(|p| p.get("vbitrate").and_then(|b| b.as_i64()))
                .filter(|b| *b > 0)
                .unwrap_or(0);
            let codec = main
                .get("sdk_params")
                .and_then(|v| v.as_str())
                .map(dy_codec)
                .unwrap_or_default();
            out.push(DyVariant {
                name: name.clone(),
                bitrate,
                flv: flv.to_string(),
                hls: hls.to_string(),
                codec,
            });
        }
        out.sort_by(|a, b| b.bitrate.cmp(&a.bitrate).then_with(|| a.name.cmp(&b.name)));
        out
    }
}

/// 出厂入口域名（`platforms_cfg.douyin.extra.host` 可覆盖）。
pub const HOST_DEFAULT: &str = "https://live.douyin.com";

impl Douyin {
    /// 当前生效的入口域名（留空回落出厂值）。
    fn host(ctx: &AdapterCtx) -> String {
        ctx.platform_cfg()
            .and_then(|c| c.extra.get("host"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| HOST_DEFAULT.to_string())
    }

    /// 抖音请求头：只带业务语义的 `Referer`，`User-Agent` 由 net 层指纹栈给出。
    fn headers(host: &str, rid: &str) -> Vec<(String, String)> {
        vec![("referer".into(), format!("{host}/{rid}"))]
    }

    async fn ensure_ttwid(&self, ctx: &AdapterCtx) -> String {
        // 平台配置显式给 cookie 优先
        if let Some(pc) = ctx.platform_cfg() {
            if !pc.cookie.is_empty() {
                return pc.cookie.clone();
            }
        }
        TTWID
            .get_or_refresh(|| async {
                let t = self.fetch_ttwid(ctx).await;
                if t.is_empty() {
                    None
                } else {
                    Some(format!("ttwid={t}"))
                }
            })
            .await
            .unwrap_or_default()
    }

    async fn fetch_ttwid(&self, ctx: &AdapterCtx) -> String {
        // UA 交给 wreq 模拟档，不手工覆盖。
        let h: vigilrec_net::Headers = Vec::new();
        // 首页抓 ttwid 是网页面，走 browse 腿（反爬最狠的一条腿）。
        let browse = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
        match browse.get(&format!("{}/", Self::host(ctx)), &h).await {
            Ok(resp) => {
                for (k, v) in &resp.headers {
                    if k.eq_ignore_ascii_case("set-cookie") && v.contains("ttwid=") {
                        // 从 set-cookie 里抠 ttwid 值
                        if let Some(pos) = v.find("ttwid=") {
                            let rest = &v[pos + 6..];
                            let val = rest.split(';').next().unwrap_or("").to_string();
                            if !val.is_empty() {
                                return val;
                            }
                        }
                    }
                }
                String::new()
            }
            Err(_) => String::new(),
        }
    }

    async fn enter(&self, ctx: &AdapterCtx, rid: &str) -> Result<DyResp, SourceError> {
        // `is_need_double_stream=false` 与 `refs/ihmily_streamget` 一致：要求接口把
        // FLV/HLS 双流一次性下发；不带该参数时部分房间只给单协议，另一协议档位缺失。
        //
        // `browser_*` 参数必须与 `ctx.browser_ua()`（也就是请求头里 wreq 模拟档
        // 实际发出的 UA）同源，`a_bogus` 也用同一个 UA 签，三者不能各写各的版本。
        let ua = ctx.browser_ua();
        let (browser_platform, browser_name, browser_version) = browser_params_from_ua(ua);
        let params = format!(
            "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&browser_language=zh-CN&browser_platform={browser_platform}&browser_name={browser_name}&browser_version={browser_version}&web_rid={rid}&is_need_double_stream=false&msToken="
        );
        let ab = crate::adapters::douyin_abogus::ab_sign(&params, ua);
        let api = format!(
            "{}/webcast/room/web/enter/?{params}&a_bogus={}",
            Self::host(ctx),
            urlencode(&ab)
        );
        let mut attempt = 0;
        loop {
            let mut h = Self::headers(&Self::host(ctx), rid);
            let ck = self.ensure_ttwid(ctx).await;
            if !ck.is_empty() {
                h.push(("cookie".into(), ck));
            }
            let api_http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
            match api_http.get(&api, &h).await {
                Ok(resp) => {
                    // 429 是平台限流，不是网络/解析故障：带上退避语义交给上层，
                    // 否则会被 TTL 重试逻辑吞成普通 Upstream。
                    if resp.status == 429 {
                        return Err(SourceError::RateLimited {
                            message: "抖音接口 429 限流".into(),
                            retry_after: None,
                        });
                    }
                    if resp.is_success() {
                        if let Ok(r) = serde_json::from_slice::<DyResp>(&resp.body) {
                            if r.status_code != 0 {
                                // 非零 status_code 是接口异常（风控/签名失效/参数错），
                                // 不等于房间下播——判 Upstream 让它按错误退避重试，
                                // 不要误报 Offline 把房间标成「未开播」。对齐 girlscam enter()。
                                // 不作废 ttwid：非零码不一定是 cookie 失效（坏房间会一直回
                                // 非零码，作废会让每次探测都去首页重取），只在空体/解析失败时换。
                                return Err(SourceError::Upstream(format!(
                                    "抖音接口返回异常 status_code={}",
                                    r.status_code
                                )));
                            }
                            if r.data.data.is_empty() {
                                // 空 data 不判离线（可能只是风控/VR 等不支持的类型）。
                                // 平台若给了 `prompts`，记下来便于排障，状态仍交上层留白。
                                if !r.data.prompts.trim().is_empty() {
                                    tracing::debug!(
                                        prompts = r.data.prompts.trim(),
                                        "抖音空 data（平台提示）"
                                    );
                                }
                                // 改过抖音号的主播：`enter_room_id` 给出正在播的数字房间号，
                                // 交回调用方按它重试一次；没有就按离线处理。
                                if !r.data.enter_room_id.is_empty() {
                                    return Ok(r);
                                }
                                // 空 data 但平台说在播（room_status==2）：把 user 带回给
                                // probe_web 落「未知」并保留主播信息，不判离线。
                                if r.data.room_status == 2 {
                                    return Ok(r);
                                }
                                return Err(SourceError::Offline);
                            }
                            return Ok(r);
                        }
                    }
                    // 空 body / 解析失败：ttwid 可能过期，清缓存后重取一次
                    if attempt == 0 {
                        attempt += 1;
                        TTWID.invalidate().await;
                        continue;
                    }
                    return Err(SourceError::Upstream("抖音接口返回异常".into()));
                }
                Err(e) => {
                    return Err(SourceError::Network(e));
                }
            }
        }
    }

    /// `enter` 取房间数据；主播改过抖音号导致空 `data` 时按 `enter_room_id`
    /// 重取真实房间（最多 2 次，防环）。probe / resolve 共用，避免条件漂移。
    async fn enter_with_retry(&self, ctx: &AdapterCtx, rid: &str) -> Result<DyResp, SourceError> {
        let mut resp = self.enter(ctx, rid).await?;
        let mut cur_rid = rid.to_string();
        let mut guard = 0;
        while resp.data.data.is_empty()
            && !resp.data.enter_room_id.is_empty()
            && resp.data.enter_room_id != cur_rid
            && guard < 2
        {
            cur_rid = resp.data.enter_room_id.clone();
            resp = self.enter(ctx, &cur_rid).await?;
            guard += 1;
        }
        Ok(resp)
    }
}

fn urlencode(s: &str) -> String {
    vigilrec_net::percent_encode(s)
}

/// 抖音状态码 + 是否有流 → 基础态（web / APP 两条通道共用同一张矩阵）。
///
/// 对齐 04§4：`status==2` 必须**同时有拉流地址**才算公开在播；有状态无地址说明
/// **本端通道不支持该直播类型**（VR/游戏等只对 APP 下发的玩法）——那是
/// [`crate::types::LiveStatus::Unsupported`]，**不是私密/门票**（判成私密会让用户
/// 去查门票，永远查不到）。`status==4` 是平台明确的下播；其余码不兜底成离线。
/// `app_has_pull` 只在 web 无流、APP 补探拿到流时为真。
fn room_status(code: i64, has_pull: bool, app_has_pull: bool) -> crate::types::LiveStatus {
    use crate::types::LiveStatus;
    match code {
        2 if has_pull || app_has_pull => LiveStatus::Public,
        2 => LiveStatus::Unsupported,
        4 => LiveStatus::Offline,
        _ => LiveStatus::Unknown,
    }
}

/// 封面口径：优先房间截图（`room.cover`），为空才回落主播头像（`avatar_thumb`）。
///
/// 头像是主播脸、不是这一场的画面，面板上区分度太低；APP 通道没有 `user` 节点，
/// 只有 `room.cover`，所以头像按 `Option` 传入。
fn cover_of(room: &DyRoom, avatar: Option<&str>) -> Option<String> {
    room.cover
        .url_list
        .first()
        .cloned()
        .or_else(|| avatar.map(str::to_string))
}

/// 能力矩阵的 `quality` 取值（`origin`/`hd`/`sd`）→ 统一档位。
///
/// 矩阵用的是平台侧口语（`origin`），而 [`crate::quality::Quality::from_name`]
/// 认的是统一码（`OD`/`HD`/`SD`）——两套词表必须显式对齐，否则用户选了
/// 「高清」会静默落回原画（`from_name("hd")` 其实能中，但 `origin` 不能）。
/// 矩阵外的值一律 `None`，由调用方回落原画。
fn dy_quality(raw: &str) -> Option<crate::quality::Quality> {
    use crate::quality::Quality;
    match raw.trim().to_ascii_lowercase().as_str() {
        "origin" | "od" => Some(Quality::Od),
        "uhd" => Some(Quality::Uhd),
        "hd" => Some(Quality::Hd),
        "sd" => Some(Quality::Sd),
        "ld" => Some(Quality::Ld),
        _ => Quality::from_name(raw),
    }
}

/// 给拉流地址补 `codec=<h264|h265>`（origin 档专用）。
///
/// 幂等：空地址、空 codec、URL 里已带 `codec=` 时原样返回，避免重复拼接。
fn with_codec(url: String, codec: &str) -> String {
    if url.is_empty() || codec.is_empty() || url.contains("codec=") {
        return url;
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}codec={codec}")
}

fn dy_codec(sdk_params: &str) -> String {
    if sdk_params.is_empty() {
        return String::new();
    }
    #[derive(Deserialize)]
    struct P {
        #[serde(default, rename = "VCodec")]
        vcodec: String,
    }
    serde_json::from_str::<P>(sdk_params)
        .map(|p| p.vcodec.to_lowercase())
        .unwrap_or_default()
}

#[async_trait]
impl SourceAdapter for Douyin {
    fn name(&self) -> &'static str {
        "douyin"
    }
    fn matches(&self, url: &str) -> bool {
        user_re().is_match(url) || is_short_link(url) || is_profile_url(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        match resolve_entry(ctx, room.url).await? {
            Entry::Web(rid) => self.probe_web(ctx, &rid).await,
            // 分享短链落到 `reflow/`：只有 APP 侧有流，不能先打 web enter。
            Entry::App { room_id, sec_uid } => self.probe_app(ctx, &room_id, &sec_uid).await,
        }
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let opaque = probe.opaque.as_ref().map(|d| &d.0);
        let field = |k: &str| {
            opaque
                .and_then(|v| v.get(k))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let rid = field("rid");
        let room_id = field("room_id");
        let sec_uid = field("sec_uid");
        if rid.is_empty() && room_id.is_empty() {
            return Err(SourceError::Upstream("probe 缺少 rid/room_id".into()));
        }
        let headers = Self::headers(&Self::host(ctx), &rid);
        // 对齐 girlscam douyin `extract_streams` + 取流段：每档保留 (flv,hls) 两条，
        // 按 vbitrate 降序；选档后优先 FLV（拉流更省），FLV 无则 HLS；再 HEAD 预检降档，
        // 全不可达退回首选交录制层重试。web 无任何流时回退 APP(amemv) 通道补取。
        let candidates = if rid.is_empty() {
            // 分享短链入口：没有 web rid，只能走 APP `reflow/info`。
            let room = self
                .app_room(ctx, "", &room_id, &sec_uid)
                .await
                .ok_or_else(|| SourceError::Upstream("抖音 APP 通道未返回房间信息".into()))?;
            if room.status != 2 {
                return Err(SourceError::Offline);
            }
            Self::stream_candidates(&room.stream_url)
        } else {
            let resp = self.enter_with_retry(ctx, &rid).await?;
            let Some(r) = resp.data.data.first() else {
                return Err(SourceError::Offline);
            };
            if r.status != 2 {
                return Err(SourceError::Offline);
            }
            let cands = Self::stream_candidates(&r.stream_url);
            if cands.is_empty() {
                // web 无流 → APP(amemv) reflow/info 通道兜底（需数字 room_id + sec_uid）。
                match self
                    .app_candidates(ctx, &rid, &r.id_str, &r.owner.sec_uid)
                    .await
                {
                    Some(v) if !v.is_empty() => v,
                    _ => {
                        return Err(SourceError::Upstream(
                            "抖音未返回可用的 FLV/HLS 流(web+app 均失败)".into(),
                        ))
                    }
                }
            } else {
                cands
            }
        };

        // 选档：`platforms_cfg.douyin.quality` 决定起始档，可达性校验往下探。
        let quality = ctx
            .platform_cfg()
            .and_then(|pc| pc.extra.get("quality"))
            .and_then(|v| dy_quality(v))
            .unwrap_or(crate::quality::Quality::Od);

        // 按起始质量重排：从起始档开始（更清晰→更糊），起始档之前（更清晰）不再探。
        let ordered = order_from_quality(candidates, quality);

        let mut fallback: Option<StreamPlan> = None;
        for cand in &ordered {
            let plan = match make_plan(cand, &headers) {
                Some(p) => p,
                None => continue,
            };
            if fallback.is_none() {
                fallback = Some(plan.clone());
            }
            let probe_url = plan_url(&plan);
            if self.stream_reachable(ctx, &headers, probe_url).await {
                return Ok(plan);
            }
            tracing::debug!(quality = %cand.quality, "抖音画质预检失败，降档");
        }
        fallback.ok_or_else(|| SourceError::Upstream("抖音无可选清晰度".into()))
    }
}

impl Douyin {
    /// web 通道探测（`live.douyin.com/{rid}`）。
    async fn probe_web(&self, ctx: &AdapterCtx, rid: &str) -> Result<Probe, SourceError> {
        let resp = match self.enter_with_retry(ctx, rid).await {
            Ok(r) => r,
            // 下播时接口返回空 `data`，但这与「房间被删/风控空体」无法区分，
            // 不能直接判离线（docs/04 §4：空 data 属未知，需连续确认）。
            // 返回 Unknown 让上层保留上次状态；当成 Err 会虚增探测失败次数。
            Err(SourceError::Offline) => {
                return Ok(Probe::offline("", crate::types::LiveStatus::Unknown))
            }
            // 限流同理：落状态按 180s 退避，比每轮当上游错误重试更稳。
            Err(SourceError::RateLimited { .. }) => {
                return Ok(Probe::offline("", crate::types::LiveStatus::RateLimited))
            }
            // 上游业务码异常/解析失败属于「无法判定」：落 unknown 保留上次状态，
            // 不挂面板红字、不计平台熔断；传输层错误仍按错误退避。
            Err(SourceError::Upstream(msg)) => {
                tracing::debug!(error = %msg, "抖音 web 探测无法判定，落 unknown");
                return Ok(Probe::offline("", crate::types::LiveStatus::Unknown));
            }
            Err(e) => return Err(e),
        };
        self.probe_web_with(ctx, rid, resp).await
    }

    /// 用一份 `enter` 同构响应（接口或网页兜底）生成 `Probe`。
    async fn probe_web_with(
        &self,
        ctx: &AdapterCtx,
        rid: &str,
        resp: DyResp,
    ) -> Result<Probe, SourceError> {
        if resp.data.data.is_empty() {
            // 平台说在播（room_status==2）却没给房间号：保留主播信息、落未知，别判离线。
            let status = if resp.data.room_status == 2 {
                crate::types::LiveStatus::Unknown
            } else {
                crate::types::LiveStatus::Offline
            };
            return Ok(Probe {
                status,
                raw_status: Some(format!("room_status={}", resp.data.room_status)),
                flags: crate::types::ProbeFlags::NONE,
                title: String::new(),
                streamer: resp.data.user.nickname.clone(),
                cover: resp.data.user.avatar_thumb.url_list.first().cloned(),
                opaque: Some(ProbeData(serde_json::json!({
                    "rid": rid,
                    "sec_uid": resp.data.user.sec_uid,
                }))),
            });
        }
        let r = &resp.data.data[0];
        let has_pull = r.stream_url.has_any_pull();
        // web 没流不等于不能录：抖音的 App-only 房间（游戏/VR 等）只经 amemv 通道
        // 下发地址。`resolve` 只在开录后调用，这里若直接判 GATED，这类房间永远不会
        // 被触发开录（APP 兜底形同虚设）。先补一次 APP 探测：拿到流仍算在播，
        // 拿不到才落 `Unsupported`。
        let app_has_pull = if r.status == 2 && !has_pull {
            matches!(
                self.app_candidates(ctx, rid, &r.id_str, &r.owner.sec_uid)
                    .await,
                Some(v) if !v.is_empty()
            )
        } else {
            false
        };
        let status = room_status(r.status, has_pull, app_has_pull);
        Ok(Probe {
            status,
            raw_status: Some(format!("status={}", r.status)),
            flags: crate::types::ProbeFlags::NONE,
            title: r.title.clone(),
            streamer: resp.data.user.nickname.clone(),
            cover: cover_of(
                r,
                resp.data
                    .user
                    .avatar_thumb
                    .url_list
                    .first()
                    .map(String::as_str),
            ),
            opaque: Some(ProbeData(serde_json::json!({
                "rid": rid,
                "room_id": r.id_str,
                "sec_uid": r.owner.sec_uid,
                "user_count": r.user_count,
            }))),
        })
    }

    /// APP 通道探测（分享短链落到 `reflow/info`，没有 web rid）。
    async fn probe_app(
        &self,
        ctx: &AdapterCtx,
        room_id: &str,
        sec_uid: &str,
    ) -> Result<Probe, SourceError> {
        let Some(room) = self.app_room(ctx, "", room_id, sec_uid).await else {
            tracing::debug!(
                room_id,
                "抖音 APP 通道未返回房间信息，探测无法判定，落 unknown"
            );
            return Ok(Probe::offline("", crate::types::LiveStatus::Unknown));
        };
        let status = room_status(room.status, room.stream_url.has_any_pull(), false);
        Ok(Probe {
            status,
            raw_status: Some(format!("app_status={}", room.status)),
            flags: crate::types::ProbeFlags::NONE,
            title: room.title.clone(),
            streamer: room.owner.nickname.clone(),
            cover: cover_of(&room, None),
            opaque: Some(ProbeData(serde_json::json!({
                "room_id": room_id,
                "sec_uid": sec_uid,
            }))),
        })
    }
}

impl Douyin {
    /// 组装各档候选（对齐 girlscam `extract_streams`）：先 `stream_data`（每档 flv+hls，
    /// 全 codec），再用老字段 `flv_pull_url` / `hls_pull_url_map` / `hls_pull_url` 兜底补缺。
    fn stream_candidates(su: &DyStreamUrl) -> Vec<DyCandidate> {
        let mut out: Vec<DyCandidate> = Vec::new();
        // 先 `live_core_sdk_data.pull_data`，再 `pull_datas`（竖屏房间只给后者）。
        for raw in su.stream_data_strs() {
            let Ok(parsed) = serde_json::from_str::<DyStreamData>(raw) else {
                continue;
            };
            for v in parsed.variants_desc() {
                // origin 的 FLV/HLS 都不自带 codec；`refs/ihmily_streamget` 对两者都补。
                // 只补一个会拿到「HLS 有编码参数、FLV 没有」的不一致地址，FLV 侧可能
                // 拉到非预期编码或无声轨。其它档位的 URL 本身已带 codec，不动。
                let is_origin = v.name.eq_ignore_ascii_case("origin");
                let hls = if is_origin {
                    with_codec(v.hls, &v.codec)
                } else {
                    v.hls
                };
                let flv = if is_origin {
                    with_codec(v.flv, &v.codec)
                } else {
                    v.flv
                };
                out.push(DyCandidate {
                    quality: v.name,
                    bitrate: v.bitrate,
                    flv,
                    hls,
                });
            }
        }
        // 兜底：`stream_data` 解析不出来（或为空）时用老字段映射。`stream_data` 可用
        // 时不再混入，避免两套顺序打架。
        if out.is_empty() {
            for (k, u) in &su.flv_pull_url {
                if !u.is_empty() {
                    out.push(DyCandidate {
                        quality: k.clone(),
                        bitrate: 0,
                        flv: u.clone(),
                        hls: String::new(),
                    });
                }
            }
            for (k, u) in &su.hls_pull_url_map {
                if !u.is_empty() {
                    out.push(DyCandidate {
                        quality: k.clone(),
                        bitrate: 0,
                        flv: String::new(),
                        hls: u.clone(),
                    });
                }
            }
            if !su.hls_pull_url.is_empty() {
                out.push(DyCandidate {
                    quality: "default".into(),
                    bitrate: 0,
                    flv: String::new(),
                    hls: su.hls_pull_url.clone(),
                });
            }
        }
        // 按 vbitrate 降序（码率缺失的排后，保持相对顺序）。
        out.sort_by_key(|c| std::cmp::Reverse(c.bitrate));
        out
    }

    /// APP(amemv) 通道：web 无流时用 `webcast/room/reflow/info` 补取候选。需要数字
    /// room_id + sec_uid；任一缺失直接 None（交上层报错）。失败也返回 None。
    async fn app_candidates(
        &self,
        ctx: &AdapterCtx,
        rid: &str,
        room_id: &str,
        sec_uid: &str,
    ) -> Option<Vec<DyCandidate>> {
        let (room_id, sec_uid) = self.resolve_app_ids(ctx, rid, room_id, sec_uid).await?;
        let room = self.app_room(ctx, rid, &room_id, &sec_uid).await?;
        let out = Self::stream_candidates(&room.stream_url);
        (!out.is_empty()).then_some(out)
    }

    /// 请求 APP(amemv) `reflow/info`，返回 `data.room`（签名/ttwid 与 web 通道共用）。
    ///
    /// `referer_rid` 只用于 Referer 头：web 通道传 web rid；分享短链入口没有 rid
    /// 就传空（Referer 退化成 `https://live.douyin.com/`，与参考实现一致）。
    async fn app_room(
        &self,
        ctx: &AdapterCtx,
        referer_rid: &str,
        room_id: &str,
        sec_uid: &str,
    ) -> Option<DyRoom> {
        let query = app_query(room_id, sec_uid);
        let ab = crate::adapters::douyin_abogus::ab_sign(&query, ctx.browser_ua());
        let url = format!(
            "https://webcast.amemv.com/webcast/room/reflow/info/?{query}&a_bogus={}",
            urlencode(&ab)
        );
        let mut h = Self::headers(&Self::host(ctx), referer_rid);
        let ck = self.ensure_ttwid(ctx).await;
        if !ck.is_empty() {
            h.push(("cookie".into(), ck));
        }
        let api_http = ctx.http_for(vigilrec_config::ProfileLeg::Api);
        let resp = api_http.get(&url, &h).await.ok()?;
        if !resp.is_success() {
            return None;
        }
        let parsed: DyAppResp = serde_json::from_slice(&resp.body).ok()?;
        if parsed.status_code != 0 {
            tracing::debug!(
                code = parsed.status_code,
                "抖音 APP 通道返回非零 status_code"
            );
            return None;
        }
        parsed.data.room
    }

    /// 解析数字 room_id / sec_uid：web 响应里 `id_str` + `owner.sec_uid` 通常都有，
    /// 直接拿来用；两者任一缺失就无法走 APP 通道（vic net 层不暴露重定向后的最终
    /// URL，不能像 girlscam 那样跟分享短链解析），此时返回 None，由上层报错。
    async fn resolve_app_ids(
        &self,
        _ctx: &AdapterCtx,
        _rid: &str,
        room_id: &str,
        sec_uid: &str,
    ) -> Option<(String, String)> {
        if !room_id.is_empty() && !sec_uid.is_empty() {
            Some((room_id.to_string(), sec_uid.to_string()))
        } else {
            None
        }
    }

    /// HEAD 预检（对齐 girlscam `stream_reachable`）：403/404/410 视为该档不可用；
    /// 405/501（不允许 HEAD）与其它错误按可用处理，避免误降档。
    async fn stream_reachable(
        &self,
        ctx: &AdapterCtx,
        headers: &Vec<(String, String)>,
        url: &str,
    ) -> bool {
        let cdn = ctx.http_for(vigilrec_config::ProfileLeg::Cdn);
        match cdn.head(url, headers).await {
            Ok(status) => !matches!(status, 403 | 404 | 410),
            Err(_) => true,
        }
    }
}

/// web/APP 通用的单档候选（对齐 girlscam `StreamCandidate`）。
#[derive(Debug, Clone)]
struct DyCandidate {
    /// 档位名（`origin` / `FULL_HD1`…），仅日志。
    quality: String,
    /// 码率（老字段无码率时为 0）。
    bitrate: i64,
    /// FLV 地址（可空）。
    flv: String,
    /// HLS 地址（可空，origin 已补 codec）。
    hls: String,
}

/// 从某个起始质量档开始重排候选（对齐 girlscam 取流「按起始档往下探」语义）：
/// 先探起始档及其**更糊**的档，避开比起始档更清晰的档（用户明确选了 HD，就不该先录原画）。
fn order_from_quality(cands: Vec<DyCandidate>, start: crate::quality::Quality) -> Vec<DyCandidate> {
    use crate::quality::Quality;
    // 各档权重（越小越清晰），未知档按 5。
    fn rank(q: &str) -> u8 {
        match q.trim().to_ascii_uppercase().as_str() {
            "ORIGIN" | "OD" | "BD" | "FULL_HD1" => 0,
            "UHD" | "UHD1" => 1,
            "HD" | "HD1" => 2,
            "SD" | "SD1" | "SD2" => 3,
            "LD" | "LD1" => 4,
            _ => 5,
        }
    }
    let start_rank = rank(start.as_str());
    let mut v = cands;
    // 稳定排序：起始档（rank==start_rank）到更糊（rank 更大）在前，按原码率序；
    // 比起始档更清晰的（rank < start_rank）挪到末尾但仍保留（万一更糊全挂还能兜底）。
    v.sort_by_key(|c| {
        let r = rank(&c.quality);
        if r >= start_rank {
            r
        } else {
            r + 100
        }
    });
    let _ = Quality::from_index; // 保持 Quality 引用（避免未用告警）
    v
}

/// 单档候选 → StreamPlan：优先 FLV，其次 HLS；都没有返回 None。
fn make_plan(cand: &DyCandidate, headers: &[(String, String)]) -> Option<StreamPlan> {
    if !cand.flv.is_empty() {
        return Some(StreamPlan::Flv(FlvPlan {
            url: cand.flv.clone(),
            headers: headers.to_vec(),
            proxy: ProxyLeg::Cdn,
        }));
    }
    if !cand.hls.is_empty() {
        return Some(StreamPlan::Hls(HlsPlan {
            single_connection: false,
            url: cand.hls.clone(),
            alternates: Vec::new(),
            headers: headers.to_vec(),
            proxy: ProxyLeg::Cdn,
            keys: HlsKeys::PLAIN,
            variant: VariantPolicy::HighestBitrate,
        }));
    }
    None
}

/// 取 StreamPlan 的探活 URL。
fn plan_url(plan: &StreamPlan) -> &str {
    match plan {
        StreamPlan::Flv(p) => &p.url,
        StreamPlan::Hls(p) => &p.url,
        StreamPlan::Direct(p) => &p.url,
        StreamPlan::Dash(p) => &p.url,
        StreamPlan::Rtmp(p) => &p.url,
        StreamPlan::Native(_) => "",
        StreamPlan::NativeGuest(_) => "",
        StreamPlan::WebRtc(_) => "",
    }
}

/// APP(amemv) `reflow/info` 的请求 query（对齐 girlscam `app_query`）。
fn app_query(room_id: &str, sec_uid: &str) -> String {
    // 键序必须与 girlscam `app_query` 完全一致（a_bogus 按此串签名）。
    let pairs = [
        (
            "verifyFp",
            "verify_hwj52020_7szNlAB7_pxNY_48Vh_ALKF_GA1Uf3yteoOY",
        ),
        ("type_id", "0"),
        ("live_id", "1"),
        ("room_id", room_id),
        ("sec_user_id", sec_uid),
        ("version_code", "99.99.99"),
        ("app_id", "1128"),
    ];
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// APP reflow/info 响应：`data.room` 结构同 web 的 `DyRoom`。
#[derive(Debug, Default, Deserialize)]
struct DyAppResp {
    #[serde(default)]
    status_code: i64,
    #[serde(default)]
    data: DyAppData,
}

#[derive(Debug, Default, Deserialize)]
struct DyAppData {
    #[serde(default)]
    room: Option<DyRoom>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 抖音查询参数/签名 UA 必须跟 net 指纹档同源（不能再写死 Chrome/116）。
    #[test]
    fn browser_params_follow_profile_ua() {
        use vigilrec_net::profile::{CHROME149_UA, FIREFOX151_UA, SAFARI26_4_UA};
        assert_eq!(
            browser_params_from_ua(CHROME149_UA),
            ("Win32", "Chrome", "149.0.0.0".to_string())
        );
        assert_eq!(
            browser_params_from_ua(SAFARI26_4_UA),
            ("MacIntel", "Safari", "26.4".to_string())
        );
        assert_eq!(
            browser_params_from_ua(FIREFOX151_UA),
            ("Win32", "Firefox", "151.0".to_string())
        );
    }

    #[test]
    fn matches_and_webrid() {
        let d = Douyin;
        assert!(d.matches("https://live.douyin.com/123456"));
        assert_eq!(web_rid("https://live.douyin.com/abc").unwrap(), "abc");
        assert_eq!(
            web_rid("https://live.douyin.com/abc?from=x").unwrap(),
            "abc"
        );
        // 尾点原样保留：`abc.` 与 `abc` 在抖音是两个不同的号。
        assert_eq!(web_rid("https://live.douyin.com/abc.").unwrap(), "abc.");
        assert_eq!(web_rid("abc.").unwrap(), "abc.");
        assert_eq!(web_rid("98765").unwrap(), "98765");
        assert!(web_rid("https://other.com/x").is_err());
    }

    #[test]
    fn parse_enter_fixture() {
        // 逐层构造，避免嵌套字符串转义出错
        let stream_data = serde_json::json!({
            "data": {"origin": {"main": {
                "hls": "http://x/a.m3u8",
                "flv": "http://x/a.flv",
                "sdk_params": "{\"VCodec\":\"H264\"}"
            }}}
        })
        .to_string();
        let json = serde_json::json!({
            "status_code": 0,
            "data": {
                "user": {"nickname": "主播A", "avatar_thumb": {"url_list": ["http://cover"]}},
                "data": [{
                    "status": 2, "title": "标题", "user_count": 10,
                    "stream_url": {
                        "live_core_sdk_data": {"pull_data": {"stream_data": stream_data}},
                        "hls_pull_url": "http://x/h.m3u8"
                    }
                }]
            }
        })
        .to_string();
        let r: DyResp = serde_json::from_str(&json).unwrap();
        assert_eq!(r.data.user.nickname, "主播A");
        assert_eq!(r.data.data[0].status, 2);
        let sd: DyStreamData = serde_json::from_str(
            &r.data.data[0]
                .stream_url
                .live_core_sdk_data
                .pull_data
                .stream_data,
        )
        .unwrap();
        // 单档时只有 origin 一条，码率缺失（fixture 没写 vbitrate）按 0 处理。
        let v = sd.variants_desc();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].name, "origin");
        assert_eq!(v[0].hls, "http://x/a.m3u8");
        assert_eq!(v[0].codec, "h264");
    }

    /// origin 的 codec 必须同时补到 FLV 和 HLS（streamget 对两者都补）。
    #[test]
    fn origin_codec_appended_to_both_flv_and_hls() {
        let stream_data = serde_json::json!({
            "data": {"origin": {"main": {
                "hls": "http://x/a.m3u8?sign=1",
                "flv": "http://x/a.flv",
                "sdk_params": "{\"vbitrate\":9000,\"VCodec\":\"H265\"}"
            }}}
        })
        .to_string();
        let su = DyStreamUrl {
            live_core_sdk_data: DySdkData {
                pull_data: DyPullData { stream_data },
            },
            ..Default::default()
        };
        let c = Douyin::stream_candidates(&su);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].flv, "http://x/a.flv?codec=h265", "FLV 也要补 codec");
        assert_eq!(
            c[0].hls, "http://x/a.m3u8?sign=1&codec=h265",
            "HLS 已有 query 时用 & 拼接"
        );
    }

    #[test]
    fn with_codec_is_idempotent() {
        assert_eq!(
            with_codec("http://x?codec=h264".into(), "h265"),
            "http://x?codec=h264",
            "已带 codec 不重复拼"
        );
        assert_eq!(with_codec(String::new(), "h264"), "");
        assert_eq!(with_codec("http://x".into(), ""), "http://x");
        assert_eq!(with_codec("http://x".into(), "h264"), "http://x?codec=h264");
        assert_eq!(
            with_codec("http://x?a=1".into(), "h264"),
            "http://x?a=1&codec=h264"
        );
    }

    /// 档位必须按 `vbitrate` 降序，不能靠 key 的字母序。
    ///
    /// `hls_pull_url_map` 是 `BTreeMap`，字母序对 `FULL_HD1`/`HD1`/`SD1` 恰好
    /// 与码率同向，所以字母序的 bug 平时看不出来；这里故意让字母序与码率**反向**
    /// （`aaa` 码率最低、`zzz` 码率最高），只有真按码率排才能通过。
    #[test]
    fn variants_sorted_by_bitrate_not_by_key() {
        let stream_data = serde_json::json!({
            "data": {
                "aaa": {"main": {
                    "hls": "http://x/low.m3u8",
                    "sdk_params": "{\"vbitrate\":600,\"VCodec\":\"h264\"}"
                }},
                "zzz": {"main": {
                    "hls": "http://x/high.m3u8",
                    "sdk_params": "{\"vbitrate\":8000,\"VCodec\":\"h265\"}"
                }},
                "mmm": {"main": {
                    "hls": "http://x/mid.m3u8",
                    "sdk_params": "{\"vbitrate\":2500,\"VCodec\":\"h264\"}"
                }},
                // 没有 main 的兄弟节点（真实响应里的 `dash`）必须被跳过。
                "dash": {"dash_stream_url": "http://x/d.mpd"}
            }
        })
        .to_string();
        let sd: DyStreamData = serde_json::from_str(&stream_data).unwrap();
        let v = sd.variants_desc();
        let names: Vec<&str> = v.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["zzz", "mmm", "aaa"], "必须按码率降序");
        assert_eq!(v[0].bitrate, 8000);
        assert_eq!(v[0].codec, "h265");
    }

    #[test]
    fn urlencode_works() {
        assert_eq!(urlencode("a b"), "a%20b");
    }

    #[test]
    fn matches_short_link() {
        let d = Douyin;
        assert!(d.matches("https://v.douyin.com/iAbCdEf/"));
        assert!(d.matches("https://v.douyin.com/xyz"));
        assert!(d.matches("https://www.douyin.com/user/MS4wLjABAAAAabc"));
        assert!(!d.matches("https://example.com/a.m3u8"));
    }

    #[test]
    fn is_short_link_only_v_douyin() {
        assert!(is_short_link("https://v.douyin.com/iAbCdEf/"));
        assert!(is_short_link("http://v.douyin.com/abc"));
        assert!(!is_short_link("https://live.douyin.com/123"));
        assert!(!is_short_link("https://www.douyin.com/x"));
    }

    #[test]
    fn is_profile_url_only_user_path() {
        assert!(is_profile_url(
            "https://www.douyin.com/user/MS4wLjABAAAAabc"
        ));
        assert!(is_profile_url(
            "https://douyin.com/user/MS4wLjABAAAAabc?from=x"
        ));
        // 分享短链跳转后的落地页也是主页，同样要抓 HTML 取 uniqueId。
        assert!(is_profile_url(
            "https://www.iesdouyin.com/share/user/MS4wLjABAAAAabc?u_code=1"
        ));
        // 直播间 / 主页以外的路径都不算主页
        assert!(!is_profile_url("https://live.douyin.com/778899"));
        assert!(!is_profile_url("https://www.douyin.com/discover"));
        assert!(!is_profile_url("https://notdouyin.com/user/x"));
    }

    /// refs `room.py:52-76`：短链最终落到 `reflow/` 时，从 query 取 room_id/sec_user_id 走 APP。
    #[test]
    fn reflow_redirect_becomes_app_entry() {
        let url = "https://webcast.amemv.com/webcast/room/reflow/info/?type_id=0&live_id=1&room_id=7389000000000000000&sec_user_id=MS4wLjABAAAAu%2Dx_y&version_code=99.99.99";
        assert_eq!(
            entry_from_url(url),
            Some(Entry::App {
                room_id: "7389000000000000000".into(),
                sec_uid: "MS4wLjABAAAAu-x_y".into(),
            }),
            "room_id 取数字房号，sec_user_id 必须 URL 解码"
        );
        // 缺 sec_user_id 时不能瞎猜：返回 None，由调用方报 Upstream。
        assert_eq!(
            entry_from_url(
                "https://webcast.amemv.com/webcast/room/reflow/info/?room_id=7389000000000000000"
            ),
            None
        );
    }

    #[test]
    fn live_redirect_becomes_web_entry() {
        assert_eq!(
            entry_from_url("https://live.douyin.com/778899"),
            Some(Entry::Web("778899".into()))
        );
    }

    /// refs `room.py:78-100`：主页 HTML 里的 `uniqueId` / `unique_id` 是唯一的二次解析依据。
    #[test]
    fn profile_html_yields_unique_id() {
        let html =
            r#"<script>window.__DATA__ = {"user":{"uniqueId":"my_unique_id","nickname":"主播"}}"#;
        let c = unique_id_re()
            .captures(html)
            .expect("uniqueId 段必须能取到");
        assert_eq!(&c[1], "my_unique_id");
        // iesdouyin 分享页是 snake_case，refs 抓的就是这一段。
        let share = r#"{"unique_id":"share_id","verification_type":1}"#;
        assert_eq!(
            &unique_id_re().captures(share).expect("unique_id 段")[1],
            "share_id"
        );
        // 取不到时返回 None（调用方据此报「请贴直播间链接」）。
        assert!(unique_id_re().captures("<html>无数据</html>").is_none());
    }

    /// 「无流」不能再伪装成私密：`status==2` + web/APP 都无流 = 本端不支持。
    #[test]
    fn status_two_without_any_stream_is_unsupported() {
        assert_eq!(
            room_status(2, false, false),
            crate::types::LiveStatus::Unsupported
        );
        // web 有流、APP 兜底拿到流，都算公开在播。
        assert_eq!(
            room_status(2, true, false),
            crate::types::LiveStatus::Public
        );
        assert_eq!(
            room_status(2, false, true),
            crate::types::LiveStatus::Public
        );
        assert_eq!(
            room_status(4, false, false),
            crate::types::LiveStatus::Offline
        );
        assert_eq!(
            room_status(1, false, false),
            crate::types::LiveStatus::Unknown
        );
    }

    /// 封面优先房间截图，空才回落主播头像（APP 通道没有头像 → None）。
    #[test]
    fn cover_prefers_room_shot_over_avatar() {
        let room: DyRoom = serde_json::from_str(
            r#"{"cover":{"url_list":["http://shot"]},"owner":{"nickname":"主播A"}}"#,
        )
        .unwrap();
        assert_eq!(
            cover_of(&room, Some("http://avatar")).as_deref(),
            Some("http://shot")
        );
        assert_eq!(cover_of(&room, None).as_deref(), Some("http://shot"));
        let no_cover: DyRoom = serde_json::from_str(r#"{"cover":{"url_list":[]}}"#).unwrap();
        assert_eq!(
            cover_of(&no_cover, Some("http://avatar")).as_deref(),
            Some("http://avatar")
        );
        assert_eq!(cover_of(&no_cover, None), None);
        // APP `reflow/info` 的 owner.nickname 是唯一名字来源。
        assert_eq!(room.owner.nickname, "主播A");
    }

    /// 改过抖音号的主播：`enter` 返回空 `data` + `enter_room_id`，字段要能解析出来。
    #[test]
    fn enter_room_id_and_room_status_deserialize() {
        let r: DyResp = serde_json::from_str(
            r#"{"status_code":0,"data":{"data":[],"enter_room_id":"7555682083511913256",
               "room_status":2,"user":{"nickname":"周火火","sec_uid":"MS4wLjABAAAAx"}}}"#,
        )
        .unwrap();
        assert!(r.data.data.is_empty());
        assert_eq!(r.data.enter_room_id, "7555682083511913256");
        assert_eq!(r.data.room_status, 2);
        assert_eq!(r.data.user.nickname, "周火火");
        assert_eq!(r.data.user.sec_uid, "MS4wLjABAAAAx");
        // 老响应没有这两个字段 → 默认空 / 0。
        let old: DyResp = serde_json::from_str(r#"{"status_code":0,"data":{"data":[]}}"#).unwrap();
        assert!(old.data.enter_room_id.is_empty());
        assert_eq!(old.data.room_status, 0);
    }
}
