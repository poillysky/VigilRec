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

impl ProxyLeg {
    /// 计划腿 → 配置腿的唯一映射（C12）。
    ///
    /// `Direct` 不是第四腿，而是「不走代理」，所以返回 `None`；其余三腿与
    /// `config::ProfileLeg` 同名对应。装配层只准调用本方法，不许再各写一份
    /// match——两处映射就是两条会漂移的真相。
    #[must_use]
    pub fn profile_leg(self) -> Option<vigilrec_config::ProfileLeg> {
        match self {
            Self::Direct => None,
            Self::Api => Some(vigilrec_config::ProfileLeg::Api),
            Self::Cdn => Some(vigilrec_config::ProfileLeg::Cdn),
            Self::Browse => Some(vigilrec_config::ProfileLeg::Browse),
        }
    }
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
pub use vigilrec_contract::KeyDecoder;

/// MOUFLON 私有加密参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouflonSpec {
    /// #EXT-X-MOUFLON:PSCH:v2:<pkey>
    pub pkey: String,
}

/// 一个 HLS 流的「密钥来源」声明（C2）。
///
/// 两个字段**语义正交**，所以是结构体而不是互斥枚举：
///
/// - [`Self::decoder`]：`#EXT-X-KEY` 取回的字节不是裸 AES key，需要平台还原；
/// - [`Self::mouflon`]：分片**文件名**本身被 MOUFLON 混淆，需要密钥表解名。
///
/// 同一路流可以两者都需要（密钥密文 + 分片名混淆），也可以都不需要（明文 +
/// 明文名）。把「怎么拿到可用的 key」收敛成一个入口，新平台只需填这个结构体，
/// 不用在 `capture` 里加分支。
///
/// 不 derive `PartialEq`：`decoder` 是函数指针，比较函数地址没有意义
/// （同一函数在不同 codegen unit 地址可能不同），编译器也会警告。
#[derive(Debug, Clone, Default)]
pub struct HlsKeys {
    /// 平台专用密钥还原器；`None` 表示 key 响应就是 16/24/32 字节明文。
    ///
    /// 明文场景（抖音 / Stripchat / 通用直链）留 `None` 即可，不用为了对称写
    /// 一个恒等函数——恒等函数会让「该还原却忘了接还原器」与「本来就不用还原」
    /// 在类型上长得一样。
    pub decoder: Option<KeyDecoder>,
    /// MOUFLON 分片名混淆参数；`None` 表示分片名是明文。
    pub mouflon: Option<MouflonSpec>,
}

impl HlsKeys {
    /// 明文流：既不还原 key，也不解分片名。
    pub const PLAIN: Self = Self {
        decoder: None,
        mouflon: None,
    };

    /// 只需密钥还原器。
    pub fn decoder(decoder: KeyDecoder) -> Self {
        Self {
            decoder: Some(decoder),
            mouflon: None,
        }
    }

    /// 只需 MOUFLON 解名。
    pub fn mouflon(spec: MouflonSpec) -> Self {
        Self {
            decoder: None,
            mouflon: Some(spec),
        }
    }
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
    /// 密钥来源声明（见 [`HlsKeys`]）。
    pub keys: HlsKeys,
    /// 媒体面「单连接顺序拉片」：清单与分片都走同一条长连接，逐片顺序下载。
    ///
    /// 对齐 SOOP 官方 APK 的连接模型（明文 HTTP + 单连接，实测比并发更快更稳，
    /// 见 docs/04 §4）。置真时采集层把分片并发钉成 1，忽略
    /// `recorder.segment_concurrency`；其余平台保持 `false` 走自适应并发。
    pub single_connection: bool,
    pub variant: VariantPolicy,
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

/// 多嘉宾房每一路轨的形态（原生分轨用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestKind {
    /// 语音多嘉宾（`flags` 同时带 `1<<2|1<<4`）：只有音频连接，每个发言人一路纯音频。
    Audio,
    /// 混合多嘉宾（`flags` 带 `1<<2`）：额外开一条视频连接，有摄像头的参与者出
    /// 「音+视频」，纯语音的出纯音频。
    Hybrid,
}

/// BIGO 原生多嘉宾分轨取流计划。
///
/// 与 [`NativePlan`] 的唯一区别是**帧不合并**：同一房间的媒体按包内 `owner`
/// （发言人 uid）分成多路，每路独立封装、独立切文件，不混音、不转码
/// （docs/04 §4）。网页混流不可信，所以多嘉宾房不允许回退 HLS。
#[derive(Debug, Clone)]
pub struct NativeGuestPlan {
    /// 与单流共用同一份 pJoin 票据（分轨不额外登录账号）。
    pub channel: vigilrec_bigo::PJoinChannelRes,
    /// 主播 uid（票据归属校验用）。分轨按包内 `owner` 分流，不是按它。
    pub owner_uid: u32,
    pub kind: GuestKind,
    /// 原生媒体 TCP 拨号出口腿（与 [`NativePlan::proxy`] 同因：按源 IP 限地域）。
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
    /// 原生多嘉宾分轨（BIGO 语音/混合多嘉宾房）。
    NativeGuest(NativeGuestPlan),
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
            StreamPlan::NativeGuest(_) => "native_guest",
        }
    }
}

/// 探测原始事实里的布尔标志位。
///
/// 适配器只负责把平台字段翻译成标志（是否被拉黑、是否地区受限），**不直接决定
/// 最终状态**；最终状态由 [`crate::status::Signals::resolve`] 统一叠加，避免每家
/// 各写一遍「封禁优先于在播」的判序且兜底不一致（docs/04 §3）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeFlags(u32);

impl ProbeFlags {
    /// 无任何标志。
    pub const NONE: Self = Self(0);
    /// 被主播拉黑 / 封禁。
    pub const BLOCKED: Self = Self(1 << 0);
    /// 地区限制 / IP 封禁 / 风控。
    pub const RESTRICTED: Self = Self(1 << 1);
    /// 付费子类：积分房（会员/按分钟扣点观看）。仅在与 `Ticket` 组合时有意义，
    /// 用来把「在线·积分」与「在线·门票」区分开（FC2 `login_only>0`）。
    pub const POINT: Self = Self(1 << 2);

    /// 是否包含 `other` 的全部位。
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// 置位（适配器按平台字段逐项插入）。
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// 探测结果（probe 产出）。
///
/// **`status` 是基础态，不是最终态**：适配器只把平台状态串/在线标志归一成基础态
/// 并填 `flags`，最终状态一律经 [`Self::resolved`] 叠加（`Signals::from_flags(...)
/// .resolve()`）。这样「封禁/受限优先于在播」的判序只有一份实现，适配器不可能漏调
/// 或调错顺序（docs/04 §3）。
#[derive(Debug, Clone)]
pub struct Probe {
    /// 基础态：平台状态串/在线标志的归一转写，**未叠加** `flags`。
    pub status: LiveStatus,
    /// 平台原始状态串 / 业务码（排障与事件用，**不参与判定**）。
    pub raw_status: Option<String>,
    /// 原始事实标志位（封禁/受限），由 [`Self::resolved`] 叠加进最终状态。
    pub flags: ProbeFlags,
    pub title: String,
    pub streamer: String,
    pub cover: Option<String>,
    /// 适配器私有、只给自家 resolve 用的上下文（不塞事件/日志）。
    pub opaque: Option<ProbeData>,
}

impl Probe {
    /// 展示用标题：平台没给直播间标题时回落主播名。
    ///
    /// 有的平台（stripchat）接口根本不返回标题，若直接把空串写进
    /// `RoomRuntimeView.room_name`，面板标题列会永远停在「检测中…」。
    pub fn display_title(&self) -> String {
        if self.title.trim().is_empty() {
            self.streamer.clone()
        } else {
            self.title.clone()
        }
    }

    /// 构造一个「未开播」探测结果。
    pub fn offline(streamer: impl Into<String>, status: LiveStatus) -> Self {
        Self {
            status,
            raw_status: None,
            flags: ProbeFlags::NONE,
            title: String::new(),
            streamer: streamer.into(),
            cover: None,
            opaque: None,
        }
    }

    /// 最终状态：基础态叠加 `flags`（封禁 → `Blocked`，受限 → `Restricted`）。
    ///
    /// **读状态的业务代码只能用它**，不要直接读 [`Self::status`]——后者是适配器
    /// 的半成品，封禁/受限标志还没叠加上去。
    pub fn resolved(&self) -> LiveStatus {
        crate::status::Signals::from_flags(self.status, self.flags).resolve()
    }

    /// 是否在播（唯一由 [`LiveStatus::is_live`] 派生）。
    pub fn live(&self) -> bool {
        self.resolved().is_live()
    }

    /// 平台内部 ID（约定：适配器存在 `opaque["source_id"]`）。
    ///
    /// 编排层据此回填 `RoomRecord.source_model_id`，下一轮探测再塞回
    /// [`crate::adapter::AdapterCtx::known_source_id`]，让「按 ID 查询」成为
    /// 主路径——主播改名后 URL 里的旧用户名已查不到，只有 ID 还认人
    /// （docs/04 §4）。
    pub fn source_id(&self) -> Option<&str> {
        self.opaque
            .as_ref()
            .and_then(|d| d.0.get(OPAQUE_SOURCE_ID))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    }

    /// 写入平台内部 ID（合并进已有 `opaque`，不覆盖适配器自己的其它键）。
    pub fn set_source_id(&mut self, id: impl Into<String>) {
        let id = id.into();
        if id.is_empty() {
            return;
        }
        let data = self
            .opaque
            .get_or_insert_with(|| ProbeData(serde_json::json!({})));
        if let Some(obj) = data.0.as_object_mut() {
            obj.insert(OPAQUE_SOURCE_ID.to_string(), serde_json::Value::String(id));
        }
    }

    /// 平台侧房间类型（鲍鱼 App 枚举：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级）。
    ///
    /// 只在适配器显式写入 [`OPAQUE_PLAT_ROOM_TYPE`] 时有值；其它平台一律 `None`，
    /// 上层不渲染类型徽标。
    pub fn plat_room_type(&self) -> Option<i64> {
        self.opaque
            .as_ref()
            .and_then(|d| d.0.get(OPAQUE_PLAT_ROOM_TYPE))
            .and_then(|v| v.as_i64())
    }
}

/// 适配器私有上下文载体（JSON）。禁止放凭据。
#[derive(Debug, Clone)]
pub struct ProbeData(pub serde_json::Value);

/// `opaque` 里平台内部 ID 的键名（[`Probe::source_id`] / [`Probe::set_source_id`] 的约定）。
pub const OPAQUE_SOURCE_ID: &str = "source_id";

/// `opaque` 里平台侧房间类型（App 原生枚举）的键名（[`Probe::plat_room_type`] 约定）。
///
/// 目前只有鲍鱼适配器写入：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级。
/// 刻意不用 `room_type` 做键名——多彩探测已在 opaque 里放了同名的自有语义字段，
/// 泛化读取会把多彩的类型数值误映射进鲍鱼的枚举徽标。
pub const OPAQUE_PLAT_ROOM_TYPE: &str = "plat_room_type";

/// 平台直播状态（对齐 05§3.6 语义态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    Public,
    Private,
    /// 虚拟私密秀（Stripchat 专属细分，取流策略同私密秀）。
    VirtualPrivate,
    P2P,
    GroupShow,
    /// 门票房（付费入场），在播但需要票。
    Ticket,
    /// 积分房（FC2 会员/按分钟扣点，`online_kind=point` 显示「积分」）。
    Point,
    /// 计时秀（Stripchat 按分钟扣点，取流策略同门票）。
    PerMinute,
    /// 在线但无流：平台接口仍报在播，实际取不到任何播放清单（主播断流/编码器掉线）。
    Stalled,
    Offline,
    /// 平台侧等待/待开播（Stripchat `status=idle`，参考项目显示「等待」）。
    Idle,
    LongOffline,
    NotFound,
    RateLimited,
    Restricted,
    Blocked,
    /// 需登录/需关注/需年龄验证，本机无有效凭据。
    AuthRequired,
    /// 平台报在播，但本端所有通道都取不到流（VR/游戏等电脑端不支持的类型）。
    ///
    /// 与 [`Self::Private`] 的区别：私密/门票是「要授权才能看」，本状态是「给了
    /// 授权也拿不到」——平台只对 APP 侧下发流，或该直播类型压根不支持电脑端。
    /// 判成私密会让用户去查门票/币，永远查不到。
    Unsupported,
    /// 无法判定（网络错/5xx/解析失败/未知状态串）。
    Unknown,
}

impl LiveStatus {
    /// 该状态对应的建议暂停时长（None=走常规轮询间隔）。
    /// 对齐 05§3.6 分级退避：Private 5s / Offline 走轮询 / LongOffline 300s / RateLimited 180s。
    pub fn backoff(&self) -> Option<Duration> {
        // 数值只在 `RetryPolicy` 维护（U4）：状态侧与错误侧共用一张表。
        crate::retry::RetryPolicy::default().for_status(*self)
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
            LiveStatus::VirtualPrivate => "virtual_private",
            LiveStatus::P2P => "p2p",
            LiveStatus::GroupShow => "group_show",
            LiveStatus::Ticket => "ticket",
            LiveStatus::Point => "point",
            LiveStatus::PerMinute => "per_minute",
            LiveStatus::Stalled => "stalled",
            LiveStatus::Offline => "offline",
            LiveStatus::Idle => "idle",
            LiveStatus::LongOffline => "long_offline",
            LiveStatus::NotFound => "not_found",
            LiveStatus::RateLimited => "rate_limited",
            LiveStatus::Restricted => "restricted",
            LiveStatus::Blocked => "blocked",
            LiveStatus::AuthRequired => "auth_required",
            LiveStatus::Unsupported => "unsupported",
            LiveStatus::Unknown => "unknown",
        }
    }

    /// 全部状态（固定顺序，供 `/api/meta/live-statuses` 遍历）。
    pub const ALL: [Self; 19] = [
        Self::Public,
        Self::Private,
        Self::VirtualPrivate,
        Self::P2P,
        Self::GroupShow,
        Self::Ticket,
        Self::Point,
        Self::PerMinute,
        Self::Stalled,
        Self::Offline,
        Self::Idle,
        Self::LongOffline,
        Self::NotFound,
        Self::RateLimited,
        Self::Restricted,
        Self::Blocked,
        Self::AuthRequired,
        Self::Unsupported,
        Self::Unknown,
    ];

    /// 展示分组：online / offline / pending / blocked / terminal。
    ///
    /// 前端按组上色、按 `online_kind` 决定「在线·X」，不再各写一份 match。
    pub fn group(&self) -> &'static str {
        match self {
            Self::Public
            | Self::Private
            | Self::VirtualPrivate
            | Self::P2P
            | Self::GroupShow
            | Self::Ticket
            | Self::Point
            | Self::PerMinute
            | Self::Stalled => "online",
            Self::Offline | Self::LongOffline | Self::Idle => "offline",
            Self::Unknown | Self::RateLimited => "pending",
            Self::Restricted | Self::Blocked | Self::AuthRequired | Self::Unsupported => "blocked",
            Self::NotFound => "terminal",
        }
    }

    /// 默认中文短标签（前端可覆盖措辞，但不该各自硬编码一套）。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Public => "在线",
            Self::Private => "私秀",
            Self::VirtualPrivate => "虚拟私密",
            Self::P2P => "P2P",
            Self::GroupShow => "群秀",
            Self::Ticket => "门票",
            Self::Point => "积分",
            Self::PerMinute => "计时秀",
            Self::Stalled => "在线·停流",
            Self::Offline => "离线",
            Self::Idle => "等待",
            Self::LongOffline => "长期离线",
            Self::NotFound => "账号不存在",
            Self::RateLimited => "限流中",
            Self::Restricted => "受限",
            Self::Blocked => "被封禁",
            Self::AuthRequired => "需登录",
            Self::Unsupported => "不支持",
            Self::Unknown => "未知",
        }
    }

    /// 颜色档（前端映射到具体 class；`green/fuchsia/orange/indigo/cyan` 仅在线用）。
    pub fn color(&self) -> &'static str {
        match self {
            Self::Public => "green",
            Self::Private | Self::VirtualPrivate => "fuchsia",
            Self::Ticket | Self::Point | Self::PerMinute => "orange",
            Self::Stalled => "amber",
            Self::P2P => "indigo",
            Self::GroupShow => "cyan",
            Self::Offline | Self::LongOffline | Self::NotFound | Self::Unsupported => "slate",
            Self::RateLimited | Self::AuthRequired | Self::Unknown | Self::Idle => "amber",
            Self::Restricted | Self::Blocked => "red",
        }
    }

    /// 是否在播（只有 `Public` 算）。
    pub fn is_live(&self) -> bool {
        matches!(self, LiveStatus::Public)
    }

    /// 在线时的二级形态；非在线（离线/不存在/限流/受限/封禁/需登录/未知）返回 `None`。
    ///
    /// 「在播」不止一种：公开大厅、私秀、门票、P2P、群秀都是主播在场，但采集策略
    /// 完全不同。对外视图用 `online + online_kind` 两级表达，本方法是唯一派生
    /// 入口，避免前端/接入层各写一份 `match`。
    pub fn online_kind(&self) -> Option<OnlineKind> {
        match self {
            LiveStatus::Public => Some(OnlineKind::Lobby),
            LiveStatus::Stalled => Some(OnlineKind::Stalled),
            LiveStatus::Private | LiveStatus::VirtualPrivate => Some(OnlineKind::Private),
            LiveStatus::Ticket | LiveStatus::Point | LiveStatus::PerMinute => {
                Some(OnlineKind::Ticket)
            }
            LiveStatus::P2P => Some(OnlineKind::P2P),
            LiveStatus::GroupShow => Some(OnlineKind::GroupShow),
            LiveStatus::Offline
            | LiveStatus::Idle
            | LiveStatus::LongOffline
            | LiveStatus::NotFound
            | LiveStatus::RateLimited
            | LiveStatus::Restricted
            | LiveStatus::Blocked
            | LiveStatus::AuthRequired
            | LiveStatus::Unsupported
            | LiveStatus::Unknown => None,
        }
    }

    /// HTTP 状态码 → 语义态（只映射能确定的鉴权/受限/限流）。
    ///
    /// 401/403/429 是「平台明确拒绝」而非网络故障：适配器据此返回一个带状态的
    /// `Probe`（而不是 `Err`），面板才能显示「需登录/受限/限流」并按状态退避。
    /// 其余码返回 `None`，由调用方按上游故障处理。
    pub fn from_http_status(code: u16) -> Option<Self> {
        match code {
            401 => Some(LiveStatus::AuthRequired),
            403 => Some(LiveStatus::Restricted),
            429 => Some(LiveStatus::RateLimited),
            _ => None,
        }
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
            "virtual_private" | "virtualprivate" => Some(LiveStatus::VirtualPrivate),
            "p2p" => Some(LiveStatus::P2P),
            "group_show" | "groupshow" => Some(LiveStatus::GroupShow),
            "ticket" => Some(LiveStatus::Ticket),
            "point" => Some(LiveStatus::Point),
            "per_minute" | "perminute" => Some(LiveStatus::PerMinute),
            "stalled" | "online_stalled" => Some(LiveStatus::Stalled),
            "offline" => Some(LiveStatus::Offline),
            "idle" | "waiting" => Some(LiveStatus::Idle),
            "long_offline" | "longoffline" => Some(LiveStatus::LongOffline),
            "not_found" | "notfound" => Some(LiveStatus::NotFound),
            "rate_limited" | "ratelimited" => Some(LiveStatus::RateLimited),
            "restricted" => Some(LiveStatus::Restricted),
            "blocked" => Some(LiveStatus::Blocked),
            "auth_required" | "authrequired" | "auth" => Some(LiveStatus::AuthRequired),
            "unsupported" => Some(LiveStatus::Unsupported),
            "unknown" => Some(LiveStatus::Unknown),
            _ => None,
        }
    }
}

/// 在线二级形态（对外视图 `online_kind`，见 docs/04 §2.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineKind {
    /// 公开大厅（公开在播）。
    Lobby,
    /// 私密秀。
    Private,
    /// 门票房。
    Ticket,
    /// 一对多（P2P）。
    P2P,
    /// 群秀。
    GroupShow,
    /// 在线但无流（平台接口仍报在播）。
    Stalled,
}

impl OnlineKind {
    /// 线上值（`ProbeResult.online_kind` / `RoomRuntimeView.online_kind`）。
    pub fn as_str(self) -> &'static str {
        match self {
            OnlineKind::Lobby => "lobby",
            OnlineKind::Private => "private",
            OnlineKind::Ticket => "ticket",
            OnlineKind::P2P => "p2p",
            OnlineKind::GroupShow => "group_show",
            OnlineKind::Stalled => "stalled",
        }
    }

    /// 从线上值还原；空串/未知返回 `None`（= 非在线）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lobby" => Some(OnlineKind::Lobby),
            "private" => Some(OnlineKind::Private),
            "ticket" => Some(OnlineKind::Ticket),
            "p2p" => Some(OnlineKind::P2P),
            "group_show" | "groupshow" => Some(OnlineKind::GroupShow),
            "stalled" => Some(OnlineKind::Stalled),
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

    /// 平台无标题时展示主播名；两者都空则仍是空串（调用方不要覆盖旧值）。
    #[test]
    fn display_title_falls_back_to_streamer() {
        let mut p = Probe::offline("主播A", LiveStatus::Public);
        assert_eq!(p.display_title(), "主播A");
        p.title = "今晚聊".into();
        assert_eq!(p.display_title(), "今晚聊");
        p.title = "   ".into();
        assert_eq!(p.display_title(), "主播A");
        let empty = Probe::offline("", LiveStatus::Offline);
        assert_eq!(empty.display_title(), "");
    }

    /// 平台内部 ID 经 `opaque["source_id"]` 存取，且不覆盖适配器自己的其它键。
    #[test]
    fn probe_source_id_roundtrip() {
        let mut p = Probe::offline("x", LiveStatus::Public);
        assert_eq!(p.source_id(), None);
        p.opaque = Some(ProbeData(serde_json::json!({ "model_id": 42 })));
        p.set_source_id("42");
        assert_eq!(p.source_id(), Some("42"));
        assert_eq!(p.opaque.as_ref().unwrap().0["model_id"], 42);
        // 空 ID 不写。
        p.set_source_id("");
        assert_eq!(p.source_id(), Some("42"));
    }

    /// T8 守卫：适配器只填基础态 + flags，最终态一律由 `resolved()` 叠加。
    #[test]
    fn probe_resolved_applies_flags() {
        let mut p = Probe::offline("x", LiveStatus::Public);
        assert_eq!(p.resolved(), LiveStatus::Public);
        assert!(p.live());
        p.flags.insert(ProbeFlags::BLOCKED);
        assert_eq!(p.resolved(), LiveStatus::Blocked);
        assert!(!p.live(), "封禁后不算在播");
        let mut r = Probe::offline("x", LiveStatus::Public);
        r.flags.insert(ProbeFlags::RESTRICTED);
        assert_eq!(r.resolved(), LiveStatus::Restricted);
        assert_eq!(
            Probe::offline("x", LiveStatus::GroupShow).resolved(),
            LiveStatus::GroupShow,
            "无标志时基础态原样透出"
        );
    }

    #[test]
    fn status_backoff_table() {
        assert_eq!(LiveStatus::Public.backoff(), None);
        for gate in [
            LiveStatus::Private,
            LiveStatus::P2P,
            LiveStatus::GroupShow,
            LiveStatus::Ticket,
        ] {
            assert_eq!(
                gate.backoff(),
                Some(Duration::from_secs(5)),
                "{gate:?} 走 5s 快探"
            );
        }
        assert_eq!(
            LiveStatus::LongOffline.backoff(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            LiveStatus::RateLimited.backoff(),
            Some(Duration::from_secs(180))
        );
        assert_eq!(
            LiveStatus::AuthRequired.backoff(),
            Some(Duration::from_secs(300))
        );
        // 平台不支持的类型（VR/游戏）比 Unknown 更慢：重试也拿不到流。
        assert_eq!(
            LiveStatus::Unsupported.backoff(),
            Some(Duration::from_secs(300))
        );
        // 无法判定不硬塞退避：交给 ErrPolicy / 常规轮询。
        assert_eq!(LiveStatus::Unknown.backoff(), None);
    }

    #[test]
    fn only_notfound_is_terminal() {
        assert!(LiveStatus::NotFound.is_terminal());
        for s in [
            LiveStatus::Public,
            LiveStatus::Private,
            LiveStatus::P2P,
            LiveStatus::GroupShow,
            LiveStatus::Ticket,
            LiveStatus::Offline,
            LiveStatus::LongOffline,
            LiveStatus::Restricted,
            LiveStatus::Blocked,
            LiveStatus::RateLimited,
            LiveStatus::AuthRequired,
            LiveStatus::Unsupported,
            LiveStatus::Unknown,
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

    /// C12 守卫：计划腿 → 配置腿必须一一同名，`Direct` 永远映射为「不走代理」。
    /// 任何一侧改名/加腿，这条测试先失败，避免映射散落回各调用点。
    #[test]
    fn proxy_leg_maps_to_config_leg_by_name() {
        use vigilrec_config::ProfileLeg;
        assert_eq!(ProxyLeg::Direct.profile_leg(), None);
        let pairs = [
            (ProxyLeg::Api, ProfileLeg::Api),
            (ProxyLeg::Cdn, ProfileLeg::Cdn),
            (ProxyLeg::Browse, ProfileLeg::Browse),
        ];
        for (plan, cfg) in pairs {
            assert_eq!(plan.profile_leg(), Some(cfg));
            assert_eq!(
                plan.profile_leg().map(ProfileLeg::as_str),
                Some(cfg.as_str()),
                "计划腿与配置腿的配置口径名必须一致"
            );
        }
        // 计划侧只覆盖取流腿；`Upload` 是封面/上传专用，不属于任何 StreamPlan。
        for cfg in ProfileLeg::ALL {
            if cfg == ProfileLeg::Upload {
                continue;
            }
            assert!(
                pairs
                    .iter()
                    .any(|(p, c)| *c == cfg && p.profile_leg() == Some(cfg)),
                "配置腿 {cfg:?} 在计划侧没有同名映射"
            );
        }
    }

    #[test]
    fn live_status_round_trips_through_str() {
        for s in [
            LiveStatus::Public,
            LiveStatus::Private,
            LiveStatus::P2P,
            LiveStatus::GroupShow,
            LiveStatus::Ticket,
            LiveStatus::Offline,
            LiveStatus::LongOffline,
            LiveStatus::NotFound,
            LiveStatus::RateLimited,
            LiveStatus::Restricted,
            LiveStatus::Blocked,
            LiveStatus::AuthRequired,
            LiveStatus::Unsupported,
            LiveStatus::Unknown,
        ] {
            assert_eq!(LiveStatus::parse(s.as_str()), Some(s), "{s:?} 不能往返");
        }
    }

    #[test]
    fn live_status_parse_accepts_debug_names_and_unknown_is_a_state() {
        // 前端/旧数据里可能存的是 Debug 名或带空格的串，都要认
        assert_eq!(LiveStatus::parse("Public"), Some(LiveStatus::Public));
        assert_eq!(
            LiveStatus::parse(" GroupShow "),
            Some(LiveStatus::GroupShow)
        );
        // `unknown` 现在是合法状态（无法判定），不再是「解析失败」。
        assert_eq!(LiveStatus::parse("unknown"), Some(LiveStatus::Unknown));
        assert_eq!(
            LiveStatus::parse("auth_required"),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(LiveStatus::parse(""), None);
        assert_eq!(LiveStatus::parse("whatever"), None);
    }

    #[test]
    fn http_status_maps_only_gate_codes() {
        assert_eq!(
            LiveStatus::from_http_status(401),
            Some(LiveStatus::AuthRequired)
        );
        assert_eq!(
            LiveStatus::from_http_status(403),
            Some(LiveStatus::Restricted)
        );
        assert_eq!(
            LiveStatus::from_http_status(429),
            Some(LiveStatus::RateLimited)
        );
        for code in [200u16, 204, 206, 404, 410, 500, 503] {
            assert_eq!(
                LiveStatus::from_http_status(code),
                None,
                "{code} 不应被当成可判定状态"
            );
        }
    }

    /// C13 守卫：在线二级形态唯一由 `LiveStatus` 派生，且线上值可往返。
    #[test]
    fn online_kind_is_unique_for_online_states() {
        let pairs = [
            (LiveStatus::Public, OnlineKind::Lobby),
            (LiveStatus::Private, OnlineKind::Private),
            (LiveStatus::VirtualPrivate, OnlineKind::Private),
            (LiveStatus::Ticket, OnlineKind::Ticket),
            (LiveStatus::Point, OnlineKind::Ticket),
            (LiveStatus::PerMinute, OnlineKind::Ticket),
            (LiveStatus::P2P, OnlineKind::P2P),
            (LiveStatus::GroupShow, OnlineKind::GroupShow),
        ];
        for (status, kind) in pairs {
            assert_eq!(status.online_kind(), Some(kind), "{status:?}");
            assert_eq!(OnlineKind::parse(kind.as_str()), Some(kind));
        }
        for status in [
            LiveStatus::Offline,
            LiveStatus::Idle,
            LiveStatus::LongOffline,
            LiveStatus::NotFound,
            LiveStatus::RateLimited,
            LiveStatus::Restricted,
            LiveStatus::Blocked,
            LiveStatus::AuthRequired,
            LiveStatus::Unsupported,
            LiveStatus::Unknown,
        ] {
            assert_eq!(status.online_kind(), None, "{status:?} 不该有在线二级形态");
        }
        assert_eq!(OnlineKind::parse(""), None);
    }

    /// T2 守卫：`Probe.live()` 只能由 `status` 派生，不允许再出现第二套布尔口径。
    #[test]
    fn probe_live_is_derived_from_status_only() {
        let online = Probe::offline("host", LiveStatus::Public);
        assert!(online.live());
        for status in [
            LiveStatus::Offline,
            LiveStatus::Ticket,
            LiveStatus::Private,
            LiveStatus::Unknown,
            LiveStatus::Unsupported,
            LiveStatus::RateLimited,
            LiveStatus::NotFound,
        ] {
            assert!(
                !Probe::offline("host", status).live(),
                "{status:?} 不应被当成在播"
            );
        }
    }

    /// `ProbeFlags` 是位标志：插入互不覆盖，`contains` 精确匹配。
    #[test]
    fn probe_flags_are_bitwise() {
        let mut f = ProbeFlags::NONE;
        assert!(!f.contains(ProbeFlags::BLOCKED));
        f.insert(ProbeFlags::RESTRICTED);
        assert!(f.contains(ProbeFlags::RESTRICTED));
        assert!(!f.contains(ProbeFlags::BLOCKED));
        f.insert(ProbeFlags::BLOCKED);
        assert!(f.contains(ProbeFlags::RESTRICTED) && f.contains(ProbeFlags::BLOCKED));
    }
}
