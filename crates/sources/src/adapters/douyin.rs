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

const DY_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/116.0.0.0 Safari/537.36";

/// 抖音适配器。
pub struct Douyin;

fn user_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"live\.douyin\.com/([A-Za-z0-9_-]+)").expect("regex"))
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

/// 从 Location 头解析出最终可读的短号。
/// VigilRec 的 `HttpResponse` 不带 `final_url`，故读重定向 `Location` 头；
/// 相对路径用短链自身 origin 拼成绝对 URL（对齐 girlscam douyin `resolve_rid` 的 `web_rid(resp.final_url)`）。
fn rid_from_location(short_url: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    let abs = if loc.starts_with("http://") || loc.starts_with("https://") {
        loc.to_string()
    } else {
        // 取短链的 scheme://host 作为基准拼相对路径。
        let (scheme, rest) = short_url.trim().split_once("://")?;
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if loc.starts_with('/') {
            format!("{scheme}://{host}{loc}")
        } else {
            format!("{scheme}://{host}/{loc}")
        }
    };
    web_rid(&abs).ok()
}

/// 解析房间短号：`live.douyin.com/<rid>` 直接取；`v.douyin.com` 短链先跟一次重定向。
/// 对齐 girlscam douyin `resolve_rid`（douyin.rs:159-181）。
async fn resolve_rid(ctx: &AdapterCtx, raw: &str) -> Result<String, SourceError> {
    if is_short_link(raw) {
        let headers: vigilrec_net::Headers = vec![("user-agent".to_string(), DY_UA.to_string())];
        let short_http = ctx.http_for(vigilrec_config::ProfileLeg::Browse);
        let resp = short_http
            .get(raw.trim(), &headers)
            .await
            .map_err(|e| SourceError::Upstream(format!("抖音短链解析失败: {e}")))?;
        // 3xx 才带 Location；若上游已直接返回 200 且落到了 live.douyin.com，也可从 body 之外兜底。
        if let Some(loc) = resp.header("location") {
            if let Some(rid) = rid_from_location(raw, loc) {
                return Ok(rid);
            }
        }
        if let Some(rid) = resp.header("location").and_then(|l| web_rid(l).ok()) {
            return Ok(rid);
        }
        return Err(SourceError::Upstream(format!(
            "抖音短链未返回可解析跳转: {raw}"
        )));
    }
    web_rid(raw)
}

/// 进程内 ttwid 缓存（失效自动重取）。
///
/// 用共享件 [`vigilrec_net::WarmupCredential`]：匿名 cookie 预热不是抖音独有
/// （C4），判定/缓存/重取规则收敛到 net 层，这里只提供「怎么抓」。
static TTWID: vigilrec_net::WarmupCredential =
    vigilrec_net::WarmupCredential::new(std::time::Duration::from_secs(7200));

fn web_rid(url: &str) -> Result<String, SourceError> {
    let s = url.trim();
    if let Some(c) = user_re().captures(s) {
        return Ok(c[1].to_string());
    }
    let s = s.trim_start_matches('@');
    if !s.is_empty() && !s.contains(['/', ':', '?', ' ']) {
        return Ok(s.to_string());
    }
    Err(SourceError::Unsupported(format!(
        "无法解析抖音房间号: {url}"
    )))
}

#[derive(Debug, Default, Deserialize)]
struct DyUrlList {
    #[serde(default)]
    #[allow(dead_code)]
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
}

#[derive(Debug, Default, Deserialize)]
struct DyUserObj {
    #[serde(default)]
    nickname: String,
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
    #[serde(default)]
    #[allow(dead_code)]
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

    fn headers(host: &str, rid: &str) -> Vec<(String, String)> {
        vec![
            ("user-agent".into(), DY_UA.into()),
            ("referer".into(), format!("{host}/{rid}")),
        ]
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
        let h = vec![("user-agent".to_string(), DY_UA.to_string())];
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
        let params = format!(
            "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=116.0.0.0&web_rid={rid}&is_need_double_stream=false&msToken="
        );
        let ab = crate::adapters::douyin_abogus::ab_sign(&params, DY_UA);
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
}

fn urlencode(s: &str) -> String {
    vigilrec_net::percent_encode(s)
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
        user_re().is_match(url) || is_short_link(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        let rid = resolve_rid(ctx, room.url).await?;
        let resp = match self.enter(ctx, &rid).await {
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
            Err(e) => return Err(e),
        };
        let r = &resp.data.data[0];
        let host = resp.data.user.nickname.clone();
        // 对齐 04§4 矩阵：`status==2` 必须**同时有拉流地址**才算公开在播；
        // 有状态无地址是门票/私密（GATED）。`status==4` 是平台明确的下播；
        // 其余码（含空 data 之外的未知值）不兜底成离线。
        let has_pull = r.stream_url.has_any_pull();
        let status = match r.status {
            2 if has_pull => crate::types::LiveStatus::Public,
            // web 没流不等于不能录：抖音的 App-only 房间（游戏/VR 等）只经 amemv
            // 通道下发地址。`resolve` 只在开录后调用，这里若直接判 GATED，这类房间
            // 永远不会被触发开录（APP 兜底形同虚设）。先补一次 APP 探测：
            // 拿到流仍算在播，拿不到才落私密/门票（GATED）。
            2 => match self
                .app_candidates(ctx, &rid, &r.id_str, &r.owner.sec_uid)
                .await
            {
                Some(v) if !v.is_empty() => crate::types::LiveStatus::Public,
                _ => crate::types::LiveStatus::Private,
            },
            4 => crate::types::LiveStatus::Offline,
            _ => crate::types::LiveStatus::Unknown,
        };
        Ok(Probe {
            status,
            raw_status: Some(format!("status={}", r.status)),
            flags: crate::types::ProbeFlags::NONE,
            title: r.title.clone(),
            streamer: host,
            cover: resp.data.user.avatar_thumb.url_list.first().cloned(),
            opaque: Some(ProbeData(
                serde_json::json!({"rid": rid, "user_count": r.user_count}),
            )),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        if !probe.live() {
            return Err(SourceError::Offline);
        }
        let rid = probe
            .opaque
            .as_ref()
            .and_then(|d| d.0.get("rid").and_then(|v| v.as_str()))
            .ok_or_else(|| SourceError::Upstream("probe 缺少 rid".into()))?
            .to_string();
        let resp = self.enter(ctx, &rid).await?;
        let r = &resp.data.data[0];
        if r.status != 2 {
            return Err(SourceError::Offline);
        }
        // 对齐 girlscam douyin `extract_streams` + 取流段：每档保留 (flv,hls) 两条，
        // 按 vbitrate 降序；选档后优先 FLV（拉流更省），FLV 无则 HLS；再 HEAD 预检降档，
        // 全不可达退回首选交录制层重试。web 无任何流时回退 APP(amemv) 通道补取。
        let headers = Self::headers(&Self::host(ctx), &rid);
        let candidates = Self::stream_candidates(&r.stream_url);

        // web 无流 → APP(amemv) reflow/info 通道兜底（需数字 room_id + sec_uid）。
        let candidates = if candidates.is_empty() {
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
            candidates
        };

        // 选档：`platforms_cfg.douyin.quality` 决定起始档，可达性校验往下探。
        let quality = ctx
            .platform_cfg()
            .and_then(|pc| pc.extra.get("quality"))
            .and_then(|v| dy_quality(v))
            .unwrap_or(crate::quality::Quality::Od);

        // 按起始质量重排：从起始档开始（更清晰→更糊），起始档之前（更清晰）不再探。
        let ordered = order_from_quality(candidates.clone(), quality);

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

    /// APP(amemv) 通道：web 无流时用 `webcast/room/reflow/info` 补取。需要数字
    /// room_id + sec_uid；缺失时先跟分享短链重定向解析。失败返回 None（交上层报错）。
    async fn app_candidates(
        &self,
        ctx: &AdapterCtx,
        rid: &str,
        room_id: &str,
        sec_uid: &str,
    ) -> Option<Vec<DyCandidate>> {
        let (room_id, sec_uid) = self.resolve_app_ids(ctx, rid, room_id, sec_uid).await?;
        let query = app_query(&room_id, &sec_uid);
        let ab = crate::adapters::douyin_abogus::ab_sign(&query, DY_UA);
        let url = format!(
            "https://webcast.amemv.com/webcast/room/reflow/info/?{query}&a_bogus={}",
            urlencode(&ab)
        );
        let mut h = Self::headers(&Self::host(ctx), rid);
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
        let room = parsed.data.room?;
        let out = Self::stream_candidates(&room.stream_url);
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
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
            proxy: ProxyLeg::Direct,
        }));
    }
    if !cand.hls.is_empty() {
        return Some(StreamPlan::Hls(HlsPlan {
            url: cand.hls.clone(),
            alternates: Vec::new(),
            headers: headers.to_vec(),
            proxy: ProxyLeg::Direct,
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

    #[test]
    fn matches_and_webrid() {
        let d = Douyin;
        assert!(d.matches("https://live.douyin.com/123456"));
        assert_eq!(web_rid("https://live.douyin.com/abc").unwrap(), "abc");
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
    fn rid_from_location_absolute_and_relative() {
        // 绝对 Location（真实短链跳转形态：落到 live.douyin.com/<rid>）
        assert_eq!(
            rid_from_location("https://v.douyin.com/abc", "https://live.douyin.com/778899")
                .as_deref(),
            Some("778899")
        );
        // 相对 Location 只会解析到同一 v.douyin.com 主机，无法得到 live.douyin.com 短号 → None
        assert_eq!(
            rid_from_location("https://v.douyin.com/abc", "/5566?enter_from=x"),
            None
        );
        // 无 live.douyin.com 无法解析
        assert_eq!(
            rid_from_location("https://v.douyin.com/abc", "https://example.com/x"),
            None
        );
    }
}
