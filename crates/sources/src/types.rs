//! L1 适配层核心类型（对齐 docs 2-分层设计/06-L1适配器扩展规范.md §3）。
//!
//! 平台差异全部收敛进 [`StreamPlan`]：`capture` 只消费 plan，绝不按平台名分支。

use std::time::Duration;

/// 出站代理腿：一次请求走哪条代理通道（对齐 net.proxies 分腿）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyLeg {
    Direct,
    Api,
    Cdn,
    Browse,
}

/// 目标容器（DirectPlan 用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Ts,
    Unknown,
}

/// 变体选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantPolicy {
    HighestBitrate,
    First,
    MaxHeight(u32),
}

/// 平台专用密钥还原函数：把 `#EXT-X-KEY` 取回的原始字节还原成 AES 密钥。
///
/// # 为什么是函数指针而不是枚举
///
/// 早先这里是 `enum KeyMode { Standard, Baoyu }`，看起来是把平台差异收敛进了
/// 类型，实际是把它搬进了**下游**：每加一个加密方式不同的平台，就得回
/// `capture` 里给 `match key_mode` 加一条分支，通用分片引擎从此认识平台名。
/// 平台多到十个以上时，`capture` 就变成一张平台清单。
///
/// 改成函数指针之后，还原逻辑留在**产出密钥的那个适配器**里，`capture` 只做
/// 「有还原器就调、没有就原样用」，不认识任何平台。适配器侧零成本：
/// `key_decoder: Some(crate::adapters::baoyu_crypto::decrypt_key_payload)`。
///
/// 返回 `None` 表示「这段字节不是我能还原的形态」——`capture` 据此报
/// 「密钥还原失败」并跳过该分片，而不是把密文当 AES key 用（那样每个分片都
/// 解出不同的垃圾，表现为整段录制全花屏，比报错难查得多）。
pub type KeyDecoder = fn(&[u8]) -> Option<Vec<u8>>;

/// MOUFLON 私有加密参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouflonSpec {
    /// #EXT-X-MOUFLON:PSCH:v2:<pkey>
    pub pkey: String,
}

/// 统一取流请求头。
pub type Headers = Vec<(String, String)>;

/// HLS 取流计划。
#[derive(Debug, Clone)]
pub struct HlsPlan {
    pub url: String,
    /// 备用清单源（已去重、已排除 `url`）。BIGO 的 `cdn_src` 会放这里，
    /// 首选源失败时采集层按顺序轮换，而不是永远死磕同一个 CDN。
    pub alternates: Vec<String>,
    pub headers: Headers,
    pub proxy: ProxyLeg,
    pub mouflon: Option<MouflonSpec>,
    pub variant: VariantPolicy,
    /// 平台专用密钥还原器；`None` 表示 key 响应就是 16/24/32 字节明文。
    ///
    /// 明文场景（抖音 / Stripchat / 通用直链）留 `None` 即可，不用为了对称写
    /// 一个恒等函数——恒等函数会让「该还原却忘了接还原器」与「本来就不用还原」
    /// 在类型上长得一样。
    pub key_decoder: Option<KeyDecoder>,
}

/// DASH（MPD）取流计划。
///
/// 与 [`HlsPlan`] 的区别只有寻址方式：HLS 是「清单里逐条列分片」，DASH 是
/// 「模板 + 时间轴展开」。展开之后两者形状完全一致，所以录制路径复用同一套
/// 分片下载引擎（21§7「复用 §09-6.5 分片下载引擎」）。
#[derive(Debug, Clone)]
pub struct DashPlan {
    /// MPD 绝对 URL。
    pub url: String,
    pub headers: Headers,
    pub proxy: ProxyLeg,
    /// 变体选择策略（按 `bandwidth`/`height` 挑一条 Representation）。
    pub variant: VariantPolicy,
}

/// FLV 取流计划。
#[derive(Debug, Clone)]
pub struct FlvPlan {
    pub url: String,
    pub headers: Headers,
    pub proxy: ProxyLeg,
}

/// 直链取流计划。
#[derive(Debug, Clone)]
pub struct DirectPlan {
    pub url: String,
    pub headers: Headers,
    pub proxy: ProxyLeg,
    pub container: Container,
}

/// RTMP 取流计划：由录制器以 `ffmpeg -c copy` 拉 `rtmp://` 流转 mpegts 落盘
/// （零转码，仅换容器，见 11§6.8 ffmpeg 边界）。**适配器只产出本 Plan，不自己拉流**。
#[derive(Debug, Clone)]
pub struct RtmpPlan {
    pub url: String,
    pub headers: Headers,
    pub proxy: ProxyLeg,
}

/// BIGO 原生（Native TCP）取流计划。
///
/// 由适配器通过已登录的 Linkd Hub 查询 `pJoinChannel2` 得到真实媒体票据与
/// 代理路由；录制层用 `vigilrec_bigo` 直接订阅原生音视频并封装成 MPEG-TS。
/// `owner_uid` 是主播 uid（视频路由过滤），`channel.sid` 是房间频道 ID。
#[derive(Debug, Clone)]
pub struct NativePlan {
    pub channel: vigilrec_bigo::PJoinChannelRes,
    pub owner_uid: u32,
    /// 原生媒体 TCP 拨号出口腿。
    ///
    /// BIGO 原生媒体服务器同样按源 IP 做地域限制，直连频繁超时/被取消；必须
    /// 走与 Linkd 相同的 api 腿代理出口，否则媒体连不稳、切出一堆无法合并的碎片。
    pub proxy: ProxyLeg,
}

/// 原生 WebRTC（Agora）取流计划。取流细节由 agora crate 消费。
#[derive(Debug, Clone)]
pub struct WebRtcPlan {
    pub app_id: String,
    pub channel: String,
    pub token: String,
    pub uid: u64,
    /// 平台原始 uid 原文。
    ///
    /// Swag(475) 的 `encrypt_ext.uid` 是 UUID，不是数字；Agora 要求按 Web SDK
    /// 约定把原文放进 `buffer.detail["6"]` 且 AP 的 `uid` 字段传 0
    /// （`refs/girlcams/app/internal/agora/pionrec.go:332-347`）。只保留 `u64`
    /// 会让 UUID 变成 0，AP 选路拿到空 cert/edges（表现为 `agora.ap_empty_body`）。
    pub uid_str: String,
    /// 该频道必须按字符串身份 join（密语 474、或 uid 本身不是数字）。
    pub string_uid: bool,
    pub proxy: ProxyLeg,
}

/// 一个平台产出的统一取流计划。
#[derive(Debug, Clone)]
pub enum StreamPlan {
    Hls(HlsPlan),
    Dash(DashPlan),
    Flv(FlvPlan),
    Direct(DirectPlan),
    WebRtc(WebRtcPlan),
    Rtmp(RtmpPlan),
    Native(NativePlan),
}

impl StreamPlan {
    /// 便于日志/事件的简短协议名。
    pub fn protocol(&self) -> &'static str {
        match self {
            StreamPlan::Hls(_) => "hls",
            StreamPlan::Dash(_) => "dash",
            StreamPlan::Flv(_) => "flv",
            StreamPlan::Direct(_) => "direct",
            StreamPlan::WebRtc(_) => "webrtc",
            StreamPlan::Rtmp(_) => "rtmp",
            StreamPlan::Native(_) => "native",
        }
    }
}

/// 探测结果（probe 产出）。
#[derive(Debug, Clone)]
pub struct Probe {
    pub live: bool,
    pub status: LiveStatus,
    pub title: String,
    pub streamer: String,
    pub cover: Option<String>,
    /// 适配器私有、只给自家 resolve 用的上下文（不塞事件/日志）。
    pub opaque: Option<ProbeData>,
}

impl Probe {
    /// 构造一个「未开播」探测结果。
    pub fn offline(streamer: impl Into<String>, status: LiveStatus) -> Self {
        Self {
            live: false,
            status,
            title: String::new(),
            streamer: streamer.into(),
            cover: None,
            opaque: None,
        }
    }
}

/// 适配器私有上下文载体（JSON）。禁止放凭据。
#[derive(Debug, Clone)]
pub struct ProbeData(pub serde_json::Value);

/// 平台直播状态（对齐 05§3.6 语义态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    Public,
    Private,
    P2P,
    GroupShow,
    Offline,
    LongOffline,
    NotFound,
    RateLimited,
    Restricted,
    Blocked,
}

impl LiveStatus {
    /// 该状态对应的建议暂停时长（None=走常规轮询间隔）。
    /// 对齐 05§3.6 分级退避：Private 5s / Offline 走轮询 / LongOffline 300s / RateLimited 180s。
    pub fn backoff(&self) -> Option<Duration> {
        match self {
            LiveStatus::Public => None,
            LiveStatus::Private | LiveStatus::P2P | LiveStatus::GroupShow => {
                Some(Duration::from_secs(5))
            }
            LiveStatus::Offline => None,
            LiveStatus::LongOffline => Some(Duration::from_secs(300)),
            LiveStatus::NotFound => Some(Duration::from_secs(300)),
            LiveStatus::RateLimited => Some(Duration::from_secs(180)),
            LiveStatus::Restricted | LiveStatus::Blocked => Some(Duration::from_secs(300)),
        }
    }

    /// 是否属于「终止监控」的终态（仅 NotFound：主播已删）。
    pub fn is_terminal(&self) -> bool {
        matches!(self, LiveStatus::NotFound)
    }

    /// 小写下划线串（事件 detail、`RoomRuntimeView.live_status` 用）。
    ///
    /// **不能用 `Debug` 名**：前端 `web/src/store/app.ts` 默认值是 `'unknown'`，
    /// `crates/httpd/src/observe_bridge.rs` 判在播靠 `live_status == "live"`。
    /// 塞 `Public` 进去面板会永远显示「未开播」。
    pub fn as_str(&self) -> &'static str {
        match self {
            LiveStatus::Public => "live",
            LiveStatus::Private => "private",
            LiveStatus::P2P => "p2p",
            LiveStatus::GroupShow => "group_show",
            LiveStatus::Offline => "offline",
            LiveStatus::LongOffline => "long_offline",
            LiveStatus::NotFound => "not_found",
            LiveStatus::RateLimited => "rate_limited",
            LiveStatus::Restricted => "restricted",
            LiveStatus::Blocked => "blocked",
        }
    }

    /// 是否在播（只有 `Public` 算）。
    pub fn is_live(&self) -> bool {
        matches!(self, LiveStatus::Public)
    }

    /// [`Self::as_str`] 的反函数。
    ///
    /// 编排层拿到的是 `RoomRuntimeView.live_status` 这类字符串（跨了
    /// `httpd` 的边界，类型信息已经丢掉），要算退避时长必须能还原回枚举。
    /// 认不出就返 `None` 让调用方按「未知」处理——默认成 `Offline` 会让
    /// 限流中的房间被当成下播、按常规间隔反复探测，正好加剧限流。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "live" | "public" => Some(LiveStatus::Public),
            "private" => Some(LiveStatus::Private),
            "p2p" => Some(LiveStatus::P2P),
            "group_show" | "groupshow" => Some(LiveStatus::GroupShow),
            "offline" => Some(LiveStatus::Offline),
            "long_offline" | "longoffline" => Some(LiveStatus::LongOffline),
            "not_found" | "notfound" => Some(LiveStatus::NotFound),
            "rate_limited" | "ratelimited" => Some(LiveStatus::RateLimited),
            "restricted" => Some(LiveStatus::Restricted),
            "blocked" => Some(LiveStatus::Blocked),
            _ => None,
        }
    }
}

/// 房间引用（传入 probe/resolve）。
#[derive(Debug, Clone)]
pub struct RoomRef<'a> {
    pub platform: &'a str,
    pub url: &'a str,
    pub name: &'a str,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn status_backoff_table() {
        assert_eq!(LiveStatus::Public.backoff(), None);
        assert_eq!(LiveStatus::Private.backoff(), Some(Duration::from_secs(5)));
        assert_eq!(
            LiveStatus::LongOffline.backoff(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            LiveStatus::RateLimited.backoff(),
            Some(Duration::from_secs(180))
        );
    }

    #[test]
    fn only_notfound_is_terminal() {
        assert!(LiveStatus::NotFound.is_terminal());
        for s in [
            LiveStatus::Public,
            LiveStatus::Private,
            LiveStatus::Offline,
            LiveStatus::LongOffline,
            LiveStatus::Restricted,
            LiveStatus::Blocked,
            LiveStatus::RateLimited,
        ] {
            assert!(!s.is_terminal(), "{s:?} 不应是终态");
        }
    }

    #[test]
    fn plan_protocol_names() {
        let p = StreamPlan::Flv(FlvPlan {
            url: "http://x/a.flv".into(),
            headers: vec![],
            proxy: ProxyLeg::Direct,
        });
        assert_eq!(p.protocol(), "flv");
    }

    #[test]
    fn live_status_round_trips_through_str() {
        for s in [
            LiveStatus::Public,
            LiveStatus::Private,
            LiveStatus::P2P,
            LiveStatus::GroupShow,
            LiveStatus::Offline,
            LiveStatus::LongOffline,
            LiveStatus::NotFound,
            LiveStatus::RateLimited,
            LiveStatus::Restricted,
            LiveStatus::Blocked,
        ] {
            assert_eq!(LiveStatus::parse(s.as_str()), Some(s), "{s:?} 不能往返");
        }
    }

    #[test]
    fn live_status_parse_accepts_debug_names_and_unknown_is_none() {
        // 前端/旧数据里可能存的是 Debug 名或带空格的串，都要认
        assert_eq!(LiveStatus::parse("Public"), Some(LiveStatus::Public));
        assert_eq!(
            LiveStatus::parse(" GroupShow "),
            Some(LiveStatus::GroupShow)
        );
        assert_eq!(LiveStatus::parse("unknown"), None);
        assert_eq!(LiveStatus::parse(""), None);
    }
}
