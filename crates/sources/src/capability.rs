//! 平台能力矩阵（`GET /api/platforms` 的数据源，前端不硬编码）。
//!
//! 对齐 `04-数据模型与API契约` §3.3 与 `23-平台谱系` §6 字段，并补一个
//! `form` 字段（[`PlatformForm`]）——**取流形态必须显式声明，不能从
//! `protocols` 反推**：`["hls"]` 对「标准 HLS / AES-128 / 私有加密 / 多 CDN」
//! 四种形态完全一样，而这四种的接入成本差一个数量级。
//!
//! # 优先级口径
//!
//! 以 `23-平台谱系` §3 为准：`generic` 是 P0（所有联调的地基），
//! `douyin`/`baoyu`/`stripchat` 是 P1（覆盖风控签名 / 会员鉴权 / 私有加密+ECH
//! 三种最难的现实问题）。矩阵里的 `priority` 与文档表**必须逐条一致**，
//! 由 [`matrix_matches_documented_priorities`] 守着——两处漂移会让看板上
//! 「P1 已交付」与实际不符。

use serde::Serialize;

use crate::lineage::{form_matches_protocols, PlatformForm, Priority};

/// 条目类别：**平台** 还是 **收流通道**。
///
/// 能力矩阵原本只装平台，但 `agora` 不是直播平台——它是实时音视频 SDK
/// （声网），一大批平台把它当底层传输用（1v1 私聊、秀场连麦、连麦 PK）。
/// 把通道塞进「平台管理」的卡片列表里，用户会以为那是又一个可以「输入房间号
/// 就开录」的平台，实际它需要链接自带 `app_id`/`channel`/`token` 全套餐。
///
/// 分出来之后：平台管理只列 [`PlatformKind::Platform`]，通道在「取流协议 →
/// WebRTC 通道」里单独配置。矩阵仍然保留 agora 条目——`agora://` 链接的
/// 房间要能建（`detect_platform` 靠适配器注册表，`create_room` 靠矩阵校验），
/// 摘掉条目会让这类房间直接报「未知平台」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    /// 直播平台（有房间号 / 房间链接）。
    Platform,
    /// 收流通道（没有「房间」概念，靠链接自带凭据）。
    Transport,
}

impl PlatformKind {
    /// 稳定标识（进 JSON）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Transport => "transport",
        }
    }

    /// 是否属于「平台管理」列表。
    pub fn is_platform(self) -> bool {
        self == Self::Platform
    }
}

/// 平台字段描述（前端据此渲染表单控件）。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlatformField {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    pub default: String,
}

impl PlatformField {
    fn select(key: &str, options: &[&str], default: &str) -> Self {
        Self {
            key: key.into(),
            kind: "select".into(),
            options: options.iter().map(|s| s.to_string()).collect(),
            default: default.into(),
        }
    }
    fn text(key: &str) -> Self {
        Self {
            key: key.into(),
            kind: "text".into(),
            options: vec![],
            default: String::new(),
        }
    }
    /// 密文单行输入（前端渲染成 `type=password` + 眼睛开关）。
    ///
    /// **必须与 `text` 分开**：落点完全一样（`state.rs` 的文本槽循环同时收
    /// `username`/`password`/`cookie`/`language`），差别只在前端要不要遮挡。
    /// 声明成 `text` 的后果是密码在弹窗里**明文回显**，而「接口永不回显真实值」
    /// 这句提示还挂在下面，前后矛盾。
    fn password(key: &str) -> Self {
        Self {
            key: key.into(),
            kind: "password".into(),
            options: vec![],
            default: String::new(),
        }
    }
    /// 多行文本（Cookie 这类整段请求头，单行输入框看不全也改不动）。
    ///
    /// 落点仍是 `PlatformConfig.cookie` 这类**结构体字段**而不是 `extra`：
    /// `state.rs` 的文本槽循环已把 `cookie` 列为可写槽位，且掩码回写拦截
    /// 也在那一层——放进 `extra` 会绕过掩码判定。
    /// 带默认值的单行文本（域名这类「有出厂值但可覆盖」的槽位）。
    ///
    /// 默认值进矩阵而不是只写死在适配器里：前端要能显示「当前生效的是什么」，
    /// 否则用户看到一个空输入框，不知道留空会用哪个域名。
    fn text_with_default(key: &str, default: &str) -> Self {
        Self {
            key: key.into(),
            kind: "text".into(),
            options: vec![],
            default: default.into(),
        }
    }

    fn textarea(key: &str) -> Self {
        Self {
            key: key.into(),
            kind: "textarea".into(),
            options: vec![],
            default: String::new(),
        }
    }
}

/// 平台能力对象（对应 `/api/platforms` 的一项）。
/// 在线房间列表的分类标签（后端下发，前端据此渲染下拉，不硬编码平台名）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RoomTab {
    pub value: String,
    pub label: String,
}

/// 两级分类分组（如 BIGO 大洲 → 国家/地区）。
///
/// 第一级 `value` 只用于前端联动分组，**不是**合法的列表请求 `tab`；
/// 实际请求用 `tabs[].value`。单级平台继续用 [`RoomTab`]，不要用这个字段。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RoomTabGroup {
    pub value: String,
    pub label: String,
    pub tabs: Vec<RoomTab>,
}

/// [`PlatformCapability::with_room_tab_groups`] 的入参：
/// `(分组值, 分组名, [(tab 值, tab 名)])`。第一级只分组，第二级进请求。
pub type RoomTabGroupSpec = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlatformCapability {
    /// 稳定 id（与配置 `platform`、`name()` 三处一致）。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 条目类别：平台 / 收流通道。
    pub kind: PlatformKind,
    /// 取流形态（决定复用哪套收流实现）。
    pub form: PlatformForm,
    /// 支持的协议（前端展示 + 与 `form` 做自洽校验）。
    pub protocols: Vec<String>,
    /// 是否需要凭据。
    pub needs_credential: bool,
    /// 优先级（`P0`..`P3`）。
    pub priority: Priority,
    /// 字段 schema。
    pub fields: Vec<PlatformField>,
    /// 平台专属能力（前端据此决定入口，不再按平台名分支）。
    pub capabilities: PlatformCapabilities,
    /// 在线列表分类（空 = 该平台没有分类筛选）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_tabs: Vec<RoomTab>,
    /// 两级分类（大洲 → 地区）。非空时前端渲染两个联动下拉，`room_tabs` 留空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_tab_groups: Vec<RoomTabGroup>,
    /// 地区筛选（与 `room_tabs` 正交，可同时生效）。空 = 该平台不支持按地区筛选。
    ///
    /// 只有上游列表接口能按地区过滤、或列表项真的带国家字段的平台才声明：
    /// Chaturbate（列表项 `country`）、Cam4（`regional` 参数）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_regions: Vec<RoomTab>,
}

/// 平台专属能力开关。默认全关，只有确实实现的平台才置 true。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PlatformCapabilities {
    /// 后端可代取房间列表（子平台 + 房间）。
    pub room_list: bool,
    /// 支持按关键词搜候选房间。
    pub candidate_search: bool,
    /// 配置弹窗需要额外的平台专属子弹窗。
    pub extra_modal: bool,
    /// 支持后端代登录 / 游客态查询。
    pub login: bool,
    /// 支持多嘉宾房按发言人分轨（目前只有 BIGO 原生语音/混合多嘉宾）。
    pub multi_guest: bool,
}

impl PlatformCapability {
    /// `form` 与 `protocols` 是否自洽（`PrivateHls` 必须声明 `hls` 等）。
    pub fn is_consistent(&self) -> bool {
        form_matches_protocols(self.form, &self.protocols)
    }

    /// 是否需要专用解密模块。
    pub fn needs_crypto_module(&self) -> bool {
        self.form.needs_crypto_module()
    }

    /// 是否走 WebRTC 栈。
    pub fn needs_webrtc(&self) -> bool {
        self.form.needs_webrtc()
    }

    /// 是否 HLS 家族。
    pub fn is_hls(&self) -> bool {
        self.form.is_hls()
    }

    /// 是否属于「现在就该实现」的优先级。
    pub fn is_immediate(&self) -> bool {
        self.priority.is_immediate()
    }

    /// 是否是真正的直播平台（而非收流通道）。
    pub fn is_platform(&self) -> bool {
        self.kind.is_platform()
    }

    /// 覆盖能力位（构造矩阵时链式调用）。
    pub fn with_capabilities(mut self, caps: PlatformCapabilities) -> Self {
        self.capabilities = caps;
        self
    }

    /// 声明在线列表分类（按顺序渲染）。
    pub fn with_room_tabs(mut self, tabs: &[(&str, &str)]) -> Self {
        self.room_tabs = tabs
            .iter()
            .map(|(value, label)| RoomTab {
                value: (*value).into(),
                label: (*label).into(),
            })
            .collect();
        self
    }

    /// 声明两级分类（第一级只分组，第二级进请求）。
    pub fn with_room_tab_groups(mut self, groups: &[RoomTabGroupSpec]) -> Self {
        self.room_tab_groups = groups
            .iter()
            .map(|(value, label, tabs)| RoomTabGroup {
                value: (*value).into(),
                label: (*label).into(),
                tabs: tabs
                    .iter()
                    .map(|(v, l)| RoomTab {
                        value: (*v).into(),
                        label: (*l).into(),
                    })
                    .collect(),
            })
            .collect();
        self
    }

    /// 声明地区筛选项（与分类正交，空值表示「全部地区」）。
    pub fn with_room_regions(mut self, regions: &[(&str, &str)]) -> Self {
        self.room_regions = regions
            .iter()
            .map(|(value, label)| RoomTab {
                value: (*value).into(),
                label: (*label).into(),
            })
            .collect();
        self
    }
}

/// 构造辅助（矩阵表用它把 6 个字段压成一行，避免 5 个平台各写 20 行）。
///
/// 默认 [`PlatformKind::Platform`]；收流通道用 [`transport`]。
fn cap(
    id: &str,
    name: &str,
    form: PlatformForm,
    protocols: &[&str],
    needs_credential: bool,
    priority: Priority,
    fields: Vec<PlatformField>,
) -> PlatformCapability {
    PlatformCapability {
        id: id.into(),
        name: name.into(),
        kind: PlatformKind::Platform,
        form,
        protocols: protocols.iter().map(|s| (*s).to_string()).collect(),
        needs_credential,
        priority,
        fields,
        capabilities: PlatformCapabilities::default(),
        room_tabs: Vec::new(),
        room_tab_groups: Vec::new(),
        room_regions: Vec::new(),
    }
}

/// 收流通道的构造辅助（与 [`cap`] 同形，只把 `kind` 置为 [`PlatformKind::Transport`]）。
fn transport(
    id: &str,
    name: &str,
    form: PlatformForm,
    protocols: &[&str],
    needs_credential: bool,
    priority: Priority,
    fields: Vec<PlatformField>,
) -> PlatformCapability {
    PlatformCapability {
        kind: PlatformKind::Transport,
        ..cap(
            id,
            name,
            form,
            protocols,
            needs_credential,
            priority,
            fields,
        )
    }
}

/// 内置平台能力矩阵（与 [`crate::registry::AdapterRegistry::builtin`] 一一对应）。
pub fn builtin_matrix() -> Vec<PlatformCapability> {
    vec![
        // 抖音：**实际只输出 HLS**。`23§1` 早期写「FLV 首选回退 HLS」，但
        // `adapters/douyin.rs` 全文只有 `StreamPlan::Hls` 一条构造（`flv_pull_url`
        // 字段带 `#[allow(dead_code)]` 从未被读），参考实现
        // `refs/streamget/.../douyin/live_stream.py:203-215` 的主路径也是
        // `origin_m3u8` + `hlsPullUrlMap`。形态取 MultiCdn：origin 高码率档 +
        // 多档 map + `first_reachable` 逐档降级，正是「master playlist + 多源降级」。
        cap(
            "douyin",
            "抖音",
            PlatformForm::MultiCdn,
            &["hls", "flv"],
            false,
            Priority::P1,
            vec![
                PlatformField::select("quality", &["origin", "uhd", "hd", "sd", "ld"], "origin"),
                // 入口域名：抖音换过域名，写死在二进制里等于每次都要重新编译。
                PlatformField::text_with_default("host", "https://live.douyin.com"),
                // Cookie 槽：不填时 `ensure_ttwid` 每次现抓首页 set-cookie，
                // 抓不到就只能带空 ttwid 打 enter，风控一收紧就全房间
                // `SourceError::Upstream`。填一次能省掉一整轮抓取。
                PlatformField::textarea("cookie"),
            ],
        ),
        // 鲍鱼：HLS + 自定义密钥（`key_decoder`，33B 密文还原），
        // 另有 WebRTC 分支但主路径是私有加密 HLS。
        cap(
            "baoyu",
            "鲍鱼盒子",
            PlatformForm::PrivateHls,
            &["hls", "flv", "webrtc"],
            true,
            Priority::P1,
            vec![
                PlatformField::text("username"),
                PlatformField::password("password"),
                // 聚合平台的接口地址是 IP:端口，换 IP 时不能靠改代码。
                PlatformField::text_with_default("host", "https://103.44.236.131:8001"),
            ],
        )
        // 鲍鱼有后端代取房间列表、代登录与专属子弹窗（docs/02、06§B7）。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: true,
            login: true,
            multi_guest: false,
        }),
        // 多彩：登录走 9875，房间列表/详情/token 走 9648 自有协议
        // （对齐参考项目 `go_ws_client.py`）。不再借鲍鱼聚合网关。
        // 注意：多彩拉流**只有 Agora RTC（WebRTC）一路**，没有 HLS/FLV，
        // 因此 protocols 只声明 webrtc，别照抄鲍鱼的三协议。
        // 游客身份是唯一登录方式，不提供账号密码（避免假配置）。
        cap(
            "duocai",
            "多彩",
            PlatformForm::WebRtc,
            &["webrtc"],
            true,
            Priority::P1,
            vec![],
        )
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: true,
            login: true,
            multi_guest: false,
        }),
        // Stripchat：多 TLD + ECH + MOUFLON 私有加密，`23§2` 明列为私有加密代表。
        cap(
            "stripchat",
            "Stripchat",
            PlatformForm::PrivateHls,
            &["hls"],
            false,
            Priority::P1,
            vec![
                PlatformField::select("preferred_codec", &["h264", "h265", "auto"], "h264"),
                PlatformField::select("language", &["en-US", "zh-CN"], "en-US"),
                // 入口域名：默认根域 `stripchat.com`（referer/origin 也强制根域——
                // `zh.` 子域的 Referer/Origin 会被 CloudFront 拦成 404 空页）。
                PlatformField::text_with_default("host", "https://stripchat.com"),
                // 分辨率上限（`stripchat.rs:339` 的 `preferred_resolution`）：
                // 取 u32 高度，`0` = 不限（只按 codec 链挑最高带宽）。
                //
                // **必须是下拉不是文本框**：这个值不是自由文本，`parse::<u32>()`
                // 失败会静默落回 0（等于用户填什么都没生效）；选项照抄参考实现
                // `refs/StripchatRecorder/frontend/src/views/SettingsView.vue:1105-1115`
                // 的 `[2160,1440,1080,720,540,480,360,240]` + `0`。
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                // 同分辨率下取高码率还是低码率（`prefers_higher_resolution`）。
                // 默认 `false` 对齐 refs（`platform/stripchat.rs:258`）：目标档位
                // 命中时优先取更低档，只有显式选 `true` 才往高码率取。
                PlatformField::select("prefers_higher_resolution", &["true", "false"], "false"),
                // MOUFLON 静态密钥表（逗号分隔 pkey）。Worker 同步不可用时
                // 的手动兜底；`stripchat.rs:344` 直接按逗号切。
                PlatformField::textarea("mouflon_keys"),
                // 登录态 / 年龄验证 / 地区都靠这条 Cookie。`sc_headers` 会把它
                // 原样附加到该平台所有请求（`stripchat.rs:83`）。
                PlatformField::textarea("cookie"),
            ],
        )
        // 上游 `/api/front/models?primaryTag=`：首页四分区，前端只渲染下拉。
        // 合法值只有 girls/couples/men/trans——`guys` 会被上游 400（refs `list_models`）。
        .with_room_tabs(&[
            ("girls", "女生"),
            ("couples", "情侣"),
            ("trans", "跨性别"),
            ("men", "男生"),
        ])
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        }),
        // Chaturbate：标准 HLS（get_edge_hls_url_ajax 直接给 master），
        // 私密/隐藏房拿不到流，`public` 但无地址判 restricted。
        cap(
            "chaturbate",
            "Chaturbate",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://chaturbate.com"),
                // 分辨率上限：0 = 最高档；非 0 取最接近该短边的变体。
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                // 登录态能提升私密房/年龄验证的成功率，公开房不填也能取流。
                PlatformField::textarea("cookie"),
            ],
        )
        // 有联盟在线列表接口（`affiliates/api/onlinerooms`），支持后端代取。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        })
        // 上游 `gender`：f 女 / m 男 / c 情侣 / s 跨性别；`is_new`/`is_hd`
        // 本地细分（联盟接口一次返回全量，筛选不影响分页）。
        .with_room_tabs(&[
            ("all", "全部"),
            ("f", "女"),
            ("m", "男"),
            ("c", "情侣"),
            ("s", "跨性别"),
            ("new", "新人"),
            ("hd", "HD"),
        ])
        // 联盟列表每项自带 `country`（2 字母国家码），按大区本地过滤；
        // 取值与上游 v2 的 `region` 词表一致（asia / europe_russia / ...）。
        .with_room_regions(&[
            ("", "全部地区"),
            ("asia", "亚洲"),
            ("europe_russia", "欧洲/俄罗斯"),
            ("northamerica", "北美"),
            ("southamerica", "南美"),
            ("other", "其他"),
        ]),
        // Cam4：标准 HLS（streamInfo 的 cdnURL），私密状态走 requestAccess。
        cap(
            "cam4",
            "Cam4",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                // 参考实现用的欧洲入口；换区时改配置即可。
                PlatformField::text_with_default("host", "https://hu.cam4.com"),
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                PlatformField::textarea("cookie"),
            ],
        )
        // 有 `directoryCams` 在线目录接口（60 条/页），支持后端代取。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        })
        // `directoryCams` 支持 `gender=female|male|shemale` 与
        // `newPerformer=true`（服务端过滤）。
        .with_room_tabs(&[
            ("all", "全部"),
            ("female", "女"),
            ("male", "男"),
            ("shemale", "跨性别"),
            ("new", "新人"),
        ])
        // `directoryCams` 支持 `regional=` 服务端过滤，取值必须大写（实测
        // 小写会被忽略、返回全量）。码表来自上游页面地区筛选。
        .with_room_regions(&[
            ("", "全部地区"),
            ("WEU", "西欧"),
            ("EEU", "东欧"),
            ("NA", "北美"),
            ("SA", "南美"),
            ("AS", "亚洲"),
            ("AF", "非洲"),
            ("OC", "大洋洲"),
        ]),
        // CamSoda：标准 HLS（edge_servers + stream_name + token 拼地址）。
        cap(
            "camsoda",
            "CamSoda",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://www.camsoda.com"),
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                PlatformField::textarea("cookie"),
            ],
        )
        // 有 `browse/react` 在线目录接口（`userList` 分页），支持后端代取。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        })
        // 上游 `gender-hide`：female 隐藏 c,t,m；couple 隐藏 f,t,m；male 隐藏 c,t,f；
        // trans 隐藏 c,f,m。
        .with_room_tabs(&[
            ("all", "全部"),
            ("female", "女"),
            ("couple", "情侣"),
            ("male", "男"),
            ("trans", "跨性别"),
        ])
        // `browse/react` 每项自带 `countryCode`（2 字母），按大区本地过滤。
        .with_room_regions(&[
            ("", "全部地区"),
            ("asia", "亚洲"),
            ("europe_russia", "欧洲/俄罗斯"),
            ("northamerica", "北美"),
            ("southamerica", "南美"),
            ("africa", "非洲"),
            ("oceania", "大洋洲"),
            ("other", "其他"),
        ]),
        // Amateur.tv：标准 HLS（fmp4 按 variant 取档）。
        cap(
            "amateurtv",
            "Amateur.tv",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://www.amateur.tv"),
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                PlatformField::textarea("cookie"),
            ],
        )
        // 有 `filteredcams` 在线目录接口（按 w/c/m/t 分类，150 条/页），支持后端代取。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        })
        // 上游 `genre` 缩写：w 女 / c 情侣 / m 男 / t 跨性别。
        .with_room_tabs(&[
            ("all", "全部"),
            ("w", "女"),
            ("c", "情侣"),
            ("m", "男"),
            ("t", "跨性别"),
        ])
        // `filteredcams` 每项 `country` 是完整国家名（实测 `Spain`），
        // 按「国家名 → 大区」本地过滤（上游没有地区参数）。
        .with_room_regions(&[
            ("", "全部地区"),
            ("asia", "亚洲"),
            ("europe_russia", "欧洲/俄罗斯"),
            ("northamerica", "北美"),
            ("southamerica", "南美"),
            ("africa", "非洲"),
            ("oceania", "大洋洲"),
            ("other", "其他"),
        ]),
        // Pandatv（原 WinkTV，2025-06-02 合并）：标准 HLS
        // （live/play 的 PlayList.hls[0].url），成人房需登录 Cookie。
        cap(
            "pandatv",
            "Pandatv",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://www.pandalive.co.kr"),
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                // needAdult / needLogin 需要登录态；公开房不填也能取流。
                PlatformField::textarea("cookie"),
                // 账号登录（/v1/member/login）：登录后可浏览 19+ 房间。
                PlatformField::text("username"),
                PlatformField::password("password"),
            ],
        )
        // 有 `/v1/live/index` 在线列表（offset/limit 分页，服务端排序轴）。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: true,
            multi_guest: false,
        })
        // 分类逐项对齐官方 APK 顶部导航（反编译 `LiveOrderType` 枚举取得）。
        // 实测（匿名 `adultShowYN=N`）分两种语义：`all` 是全集（119 条），
        // `realtime`（24 条）/ `newbj`（5 条）是**筛选子集**；`order:` 前缀项
        // 是**纯排序**（同一全集只换序），前端会拆成两个下拉并拼成
        // `筛选:排序` 复合 tab（如 `realtime:viewcount`），服务端支持自由组合。
        .with_room_tabs(&[
            ("all", "全部"),
            ("realtime", "无时差 LIVE+"),
            ("newbj", "新主播"),
            ("order:new", "最新"),
            ("order:viewcount", "观看量"),
        ]),
        // SOOP（ex-AfreecaTV）：标准 HLS（web 五步链），但**无 master 清单**，
        // 每清晰度一发 aid + 调度，档位在适配器层按 `preferred_resolution` 选定。
        // 公开房匿名可看；19+/限区/密码房需要登录态（账密登录 LoginAction.php
        // 已接入，见 docs/04 SOOP 账号侧）。
        cap(
            "soop",
            "SOOP",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://play.sooplive.com"),
                PlatformField::select(
                    "preferred_resolution",
                    &[
                        "0", "2160", "1440", "1080", "720", "540", "480", "360", "240",
                    ],
                    "0",
                ),
                // 19+/限区/密码房需要；公开房不填也能取流。
                PlatformField::textarea("cookie"),
                // 账号登录（LoginAction.php）：登录后可看 19+/限区房。
                PlatformField::text("username"),
                PlatformField::password("password"),
            ],
        )
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: true,
            multi_guest: false,
        })
        // 分类**全部来自接口**（`application/live/a/category`），前端动态注入「分类」
        // 下拉，这里不放分类值。`room_tabs` 只放纯排序项（`order:` 前缀），
        // 弹窗里拆成「排序」下拉：view_cnt=观看量 / broad_start=最新开播。
        .with_room_tabs(&[
            ("order:view_cnt", "观看量"),
            ("order:broad_start", "最新开播"),
        ]),
        // BIGO LIVE：播放地址来自 `getInternalStudioInfo` 的
        // `hls_src`。部分分片带 `#EXT-X-BIGO-WEB-PROTECTION`（前两个 TS 包
        // 前 16 字节 xorshift 掩码），因此形态归 `PrivateHls`，不能当标准 HLS。
        // 另外有已登录账号时优先走原生 TCP 原画（`native`，pJoinChannel2），
        // 普通房原生不可用才回退网页 HLS；多嘉宾房只允许原生。
        cap(
            "bigo",
            "BIGO LIVE",
            PlatformForm::PrivateHls,
            &["hls", "native"],
            false,
            Priority::P2,
            vec![
                PlatformField::text_with_default("host", "https://www.bigo.tv"),
                // 可选登录态：部分房间 `needLogin=true` 时才需要 `uniqid`，
                // 普通公开房间不填也能取流。
                PlatformField::textarea("cookie"),
            ],
        )
        // 官网 `/OInterface/getRegionList`：大洲 → 国家/地区两级分类，地区表与
        // 适配器白名单共用 `BIGO_REGION_GROUPS`，避免 UI 与请求校验漂移。
        .with_room_tab_groups(crate::adapters::bigo::BIGO_REGION_GROUPS)
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            // 多嘉宾房按发言人分轨（`StreamPlan::NativeGuest`，docs/04 §4）。
            multi_guest: true,
        }),
        // FC2 Live：WebSocket 取清单（`get_hls_information`），清单本身是标准
        // HLS（每个 mode 一条媒体清单），归 `StandardHls`。成人页与普通页
        // 共用同一套接口；`cookie` 只影响登录态（成人/付费房）。
        cap(
            "fc2",
            "FC2 Live",
            PlatformForm::StandardHls,
            &["hls"],
            false,
            Priority::P2,
            vec![
                // 目标画质（对齐 fc2-live-dl-go `--quality`）：空=当前最高可用档。
                // 排在 Cookie 之前：画质是常用项，Cookie 是长文本、填完很少再动。
                PlatformField::select(
                    "quality",
                    &[
                        "", "150Kbps", "400Kbps", "1.2Mbps", "2Mbps", "3Mbps", "sound",
                    ],
                    "",
                ),
                // 登录态 / 成人内容年龄验证：`l_ortkn` 用于 getControlServer 的
                // `orz` 参数，整条 Cookie 也会随请求发送（`fc2.rs` 的 `fc2_headers`）。
                PlatformField::textarea("cookie"),
            ],
        )
        // 两套 `allchannellist.php`：成人区 / 普通区。
        .with_room_tabs(&[("adult", "成人区"), ("all", "普通区")])
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: false,
            login: false,
            multi_guest: false,
        }),
        // Agora：**收流通道，不是直播平台**。
        //
        // 声网是实时音视频 SDK，被一批平台当底层传输用（1v1 私聊、秀场连麦、
        // 连麦 PK 全走它的 RTP）。它没有「房间号」概念——一条 `agora://`
        // 链接必须自带 `app_id`/`channel`/`token`（或 474/475 密语）才跑得起来，
        // 所以放进「平台管理」的卡片列表只会误导：用户会以为填个号就能开录。
        //
        // 条目仍留在矩阵里：`agora://` 房间的 `create_room` 要过矩阵校验
        // （`crates/httpd/src/rooms_api.rs` 的 `known` 判断），摘掉就等于
        // 让这类房间报「未知平台」。类别由 `kind` 区分，前端据此把它渲染到
        // 「取流协议 → WebRTC 通道」而不是平台卡片网格。
        transport(
            "agora",
            "Agora WebRTC",
            PlatformForm::WebRtc,
            &["webrtc"],
            true,
            Priority::P1,
            vec![
                // `app_id` 走 `extra`：URL 里没写时回落到这里（`adapters/agora.rs`
                // 的 probe/resolve 都读它）。同一个 Agora 项目下可以有多个频道。
                PlatformField::text("app_id"),
                // 通道没有「平台凭据」，但有**全局编码策略**，见下面
                // `agora_global_fields()`——它们不属于单个通道条目，由
                // 设置页的「WebRTC 通道」卡直接读写 `config.agora.*`。
            ],
        ),
        // generic：直链，`23§3.1` 定为 P0（所有联调的地基）。
        cap(
            "generic",
            "通用直链",
            PlatformForm::Direct,
            &["hls", "flv", "direct"],
            false,
            Priority::P0,
            vec![],
        ),
    ]
}

/// 按 id 取能力条目。
/// 平台根域（探活用的入口 URL，**不含房间路径**）。
///
/// 只收录 URL 可能是裸房间名、无法从 URL 反推域名的平台；返回 `None` 时由
/// 调用方按房间 URL 的 origin 探活。数值必须与 [`builtin_matrix`] 里 `host`
/// 字段的默认值一致（有单测对齐），否则「整站可达」判断会打到一个错误的域。
pub fn platform_home(id: &str) -> Option<&'static str> {
    match id {
        "douyin" => Some(crate::adapters::douyin::HOST_DEFAULT),
        "stripchat" => Some(crate::adapters::stripchat::HOST_DEFAULT),
        "baoyu" => Some(crate::adapters::baoyu::HOST_DEFAULT),
        // duocai 走自有 ws 协议（9875 登录 / 9648 房间），没有统一 HTTP 入口根域；
        // 曾误抄成 baoyu 的 `103.44.236.131:8001`（那是鲍鱼聚合网关，与多彩无关）。
        "duocai" => None,
        "bigo" => Some(crate::adapters::bigo::HOST_DEFAULT),
        "chaturbate" => Some(crate::adapters::chaturbate::HOST_DEFAULT),
        "cam4" => Some(crate::adapters::cam4::HOST_DEFAULT),
        "camsoda" => Some(crate::adapters::camsoda::HOST_DEFAULT),
        "amateurtv" => Some(crate::adapters::amateurtv::HOST_DEFAULT),
        "pandatv" => Some(crate::adapters::pandatv::HOST_DEFAULT),
        "soop" => Some(crate::adapters::soop::HOST_DEFAULT),
        _ => None,
    }
}

pub fn find(id: &str) -> Option<PlatformCapability> {
    builtin_matrix().into_iter().find(|c| c.id == id)
}

/// 只要真正的直播平台（过滤掉收流通道）。
///
/// `GET /api/platforms` 的「平台管理」列表用它：Agora 是通道不是平台，
/// 混进平台卡片网格会让用户以为「填个房间号就能录」。
pub fn platforms_only() -> Vec<PlatformCapability> {
    builtin_matrix()
        .into_iter()
        .filter(PlatformCapability::is_platform)
        .collect()
}

/// 只要收流通道（目前只有 Agora）。
///
/// 与 [`platforms_only`] 成对：设置页的「WebRTC 通道」卡用它判断
/// 「该不该显示这张卡」，而不是在模板里硬编码 `platforms.some(p => p.id === 'agora')`。
pub fn transports_only() -> Vec<PlatformCapability> {
    builtin_matrix()
        .into_iter()
        .filter(|c| !c.is_platform())
        .collect()
}

/// 按优先级排序后的矩阵（P0 在前，同优先级保持注册顺序）。
///
/// 前端平台下拉按这个顺序渲染：把 P3 平台排在最前面会让用户以为它最该用。
pub fn matrix_by_priority() -> Vec<PlatformCapability> {
    let mut m = builtin_matrix();
    m.sort_by_key(|c| c.priority.rank());
    m
}

/// `23§1` 表里登记的优先级（文档是唯一来源，代码与之对齐）。
///
/// **只列文档明确写了的平台**；`agora` 不在 `23§1` 的 4 平台表里（它是
/// `11-媒体面` 的形态），矩阵给它 P1 是因为它已有完整实现。
pub fn documented_priorities() -> Vec<(&'static str, Priority)> {
    vec![
        ("douyin", Priority::P1),
        ("baoyu", Priority::P1),
        ("stripchat", Priority::P1),
        ("generic", Priority::P0),
    ]
}

/// 矩阵优先级是否与 `23§1` 文档表逐条一致。
pub fn matrix_matches_documented_priorities() -> Result<(), String> {
    let m = builtin_matrix();
    for (id, want) in documented_priorities() {
        let got = m
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| format!("矩阵缺少文档登记的平台 `{id}`"))?
            .priority;
        if got != want {
            return Err(format!(
                "平台 `{id}` 优先级漂移：文档 {} / 矩阵 {}",
                want.as_str(),
                got.as_str()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn matrix_covers_all_platforms() {
        let m = builtin_matrix();
        assert_eq!(m.len(), 14);
        let ids: Vec<_> = m.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "douyin",
                "baoyu",
                "duocai",
                "stripchat",
                "chaturbate",
                "cam4",
                "camsoda",
                "amateurtv",
                "pandatv",
                "soop",
                "bigo",
                "fc2",
                "agora",
                "generic"
            ]
        );
    }

    /// 根域探活表必须与各平台 `host` 字段默认值一致，否则会打到错误域名。
    #[test]
    fn platform_home_matches_host_default() {
        for id in [
            "douyin",
            "stripchat",
            "baoyu",
            "bigo",
            "chaturbate",
            "cam4",
            "camsoda",
            "amateurtv",
            "pandatv",
            "soop",
        ] {
            let cap = find(id).unwrap();
            let host = cap
                .fields
                .iter()
                .find(|f| f.key == "host")
                .map(|f| f.default.as_str());
            assert_eq!(
                platform_home(id),
                host,
                "平台 {id} 的根域与 host 默认值不一致"
            );
        }
        assert_eq!(platform_home("fc2"), None);
        // duocai 走自有 ws 协议，无统一 HTTP 根域（曾误填 baoyu 的 8001 网关）。
        assert_eq!(platform_home("duocai"), None);
    }

    #[test]
    fn douyin_needs_no_credential() {
        let m = builtin_matrix();
        let dy = m.iter().find(|p| p.id == "douyin").unwrap();
        assert!(!dy.needs_credential);
        assert!(dy.protocols.contains(&"flv".to_string()));
    }

    #[test]
    fn room_list_platforms_declare_tabs() {
        let m = builtin_matrix();
        for id in ["chaturbate", "cam4", "camsoda", "amateurtv", "pandatv"] {
            let p = m.iter().find(|p| p.id == id).unwrap();
            assert!(p.capabilities.room_list, "{id} 应声明 room_list");
            assert!(p.room_tabs.len() > 1, "{id} 应声明分类");
            assert_eq!(
                p.room_tabs.first().map(|t| t.value.as_str()),
                Some("all"),
                "{id} 的第一个分类必须是 all"
            );
        }
    }

    /// 走平台专属端点（`/api/platforms/{id}/rooms`）的三个平台也要把分类声明进矩阵：
    /// 前端只渲染后端下发的值，不能再维护 `STRIPCHAT_TABS`/`FC2_TABS`/`BIGO_REGIONS`。
    #[test]
    fn dedicated_room_list_platforms_declare_tabs() {
        let m = builtin_matrix();
        let sc = m.iter().find(|p| p.id == "stripchat").unwrap();
        assert!(sc.capabilities.room_list);
        assert_eq!(
            sc.room_tabs
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>(),
            crate::adapters::stripchat::STRIPCHAT_ROOM_TABS,
            "stripchat 分类值必须与适配器白名单一致"
        );

        let fc = m.iter().find(|p| p.id == "fc2").unwrap();
        assert!(fc.capabilities.room_list);
        assert_eq!(
            fc.room_tabs
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>(),
            crate::adapters::fc2::FC2_ROOM_TABS,
            "fc2 分类值必须与适配器白名单一致"
        );

        let bg = m.iter().find(|p| p.id == "bigo").unwrap();
        assert!(bg.capabilities.room_list);
        assert!(
            bg.room_tabs.is_empty(),
            "bigo 用两级分类，room_tabs 必须留空"
        );
        assert_eq!(
            bg.room_tab_groups.len(),
            crate::adapters::bigo::BIGO_REGION_GROUPS.len()
        );
        assert_eq!(
            bg.room_tab_groups.first().map(|g| g.value.as_str()),
            Some("ALL")
        );
    }

    /// SOOP：分类来自接口（动态），矩阵只声明排序项；room_list 打开、支持搜索。
    #[test]
    fn soop_declares_sort_tabs_not_categories() {
        let s = find("soop").unwrap();
        assert!(s.capabilities.room_list, "soop 应声明 room_list");
        assert!(s.capabilities.candidate_search, "soop 应支持搜索");
        // 分类不硬编码：room_tabs 里只能有排序项，绝无固定分类值。
        assert!(
            s.room_tabs.iter().all(|t| t.value.starts_with("order:")),
            "soop 的 room_tabs 只能是 order: 排序项"
        );
        assert_eq!(
            s.room_tabs
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>(),
            vec!["order:view_cnt", "order:broad_start"]
        );
    }

    #[test]
    fn serializes_to_json() {
        let m = builtin_matrix();
        let j = serde_json::to_string(&m[0]).unwrap();
        assert!(j.contains("\"id\":\"douyin\""));
        assert!(j.contains("\"type\":\"select\""));
        // 形态与优先级都进 JSON：前端要按形态分组展示、按优先级排序。
        // 抖音是 `multi_cdn` 不是 `flv`——适配器只产出 HLS（见 `builtin_matrix`
        // 里 douyin 那段注释），早期声明成 `flv` 让界面显示「FLV 直拉」是错的。
        assert!(j.contains("\"form\":\"multi_cdn\""), "{j}");
        assert!(j.contains("\"priority\":\"P1\""), "{j}");
    }

    /// 密码字段必须声明成 `password`，否则前端明文回显。
    ///
    /// 判据不是「字段名里有 password」，而是「这个值是不是登录凭据」：
    /// 声明成 `text` 时弹窗会把密码当普通文本显示，而同一张卡下面还挂着
    /// 「接口永不回显真实值」的提示——自相矛盾。
    #[test]
    fn credential_fields_are_declared_as_password() {
        let by = find("baoyu").unwrap();
        let f = by.fields.iter().find(|f| f.key == "password").unwrap();
        assert_eq!(f.kind, "password", "baoyu.password 必须遮挡");
        // 账号是可见的（要能核对填错没），不能一起遮挡。
        let u = by.fields.iter().find(|f| f.key == "username").unwrap();
        assert_eq!(u.kind, "text");
    }

    /// `23§1` 的优先级表是唯一来源，矩阵漂移会让看板说谎。
    #[test]
    fn priorities_match_document() {
        matrix_matches_documented_priorities().unwrap();
    }

    /// generic 必须是 P0（地基）且排在注册表最后（兜底）。
    #[test]
    fn generic_is_skeleton_priority() {
        let g = find("generic").unwrap();
        assert_eq!(g.priority, Priority::P0);
        assert_eq!(g.form, PlatformForm::Direct);
        assert!(!g.needs_credential);
    }

    /// 每个条目的 `form` 都必须与 `protocols` 自洽，否则接入时会选错收流实现。
    #[test]
    fn every_entry_is_form_consistent() {
        for c in builtin_matrix() {
            assert!(c.is_consistent(), "{} 的 form 与 protocols 不自洽", c.id);
        }
    }

    /// 私有加密平台必须被标出来——否则「接完 m3u8 解析」就被当成完工。
    #[test]
    fn private_encryption_platforms_are_flagged() {
        let m = builtin_matrix();
        let private: Vec<_> = m
            .iter()
            .filter(|c| c.needs_crypto_module())
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(private, vec!["baoyu", "stripchat", "bigo"]);
    }

    #[test]
    fn webrtc_platforms_are_duocai_and_agora() {
        let m = builtin_matrix();
        let wr: Vec<_> = m
            .iter()
            .filter(|c| c.needs_webrtc())
            .map(|c| c.id.as_str())
            .collect();
        // 多彩只有 Agora RTC 一路；Agora 本身是收流通道。
        assert_eq!(wr, vec!["duocai", "agora"]);
    }

    /// HLS 家族 = 实际产出 `StreamPlan::Hls` 的平台。
    ///
    /// 判据不是「文档怎么写」而是「适配器返回什么」：`douyin` 早期被声明成
    /// `Flv`（照抄 `23§1` 的「FLV 首选回退 HLS」），但 `adapters/douyin.rs`
    /// 全文只有 `StreamPlan::Hls` 一条构造，`flv_pull_url` 字段带
    /// `#[allow(dead_code)]` 从未被读——声明与实现脱节会让界面显示「FLV 直拉」
    /// 而实际跑的是 m3u8。
    #[test]
    fn hls_family_matches_adapters_that_actually_emit_hls() {
        let m = builtin_matrix();
        let ids: Vec<_> = m
            .iter()
            .filter(|c| c.is_hls())
            .map(|c| c.id.as_str())
            .collect();
        // douyin/baoyu/stripchat/chaturbate/cam4/camsoda/amateurtv/pandatv/bigo/fc2
        // 都产出 HLS；duocai 是 WebRTC，agora 是 WebRTC，generic 是 Direct。
        assert_eq!(
            ids,
            vec![
                "douyin",
                "baoyu",
                "stripchat",
                "chaturbate",
                "cam4",
                "camsoda",
                "amateurtv",
                "pandatv",
                "soop",
                "bigo",
                "fc2"
            ]
        );
    }

    #[test]
    fn sorted_matrix_puts_p0_first() {
        let m = matrix_by_priority();
        assert_eq!(m[0].id, "generic");
        assert_eq!(m[0].priority, Priority::P0);
        let ranks: Vec<u8> = m.iter().map(|c| c.priority.rank()).collect();
        let mut sorted = ranks.clone();
        sorted.sort_unstable();
        assert_eq!(ranks, sorted);
    }

    #[test]
    fn agora_is_the_only_transport() {
        let m = builtin_matrix();
        let transports: Vec<&str> = m
            .iter()
            .filter(|c| !c.is_platform())
            .map(|c| c.id.as_str())
            .collect();
        // 只有 Agora：声网是实时音视频 SDK，被别的平台当传输用，没有房间号。
        assert_eq!(transports, vec!["agora"]);
        // 其余条目必须仍是平台，否则「平台管理」列表会漏条目。
        let platforms: Vec<&str> = m
            .iter()
            .filter(|c| c.is_platform())
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(
            platforms,
            vec![
                "douyin",
                "baoyu",
                "duocai",
                "stripchat",
                "chaturbate",
                "cam4",
                "camsoda",
                "amateurtv",
                "pandatv",
                "soop",
                "bigo",
                "fc2",
                "generic"
            ]
        );
    }

    #[test]
    fn partition_helpers_cover_the_whole_matrix() {
        let all = builtin_matrix().len();
        let p = platforms_only();
        let t = transports_only();
        // 分区必须无损：加起来等于全表，且没有交集。
        assert_eq!(p.len() + t.len(), all);
        assert!(t.iter().all(|c| !c.is_platform()));
        assert!(p.iter().all(PlatformCapability::is_platform));
    }

    #[test]
    fn kind_serializes_to_stable_strings() {
        // 前端靠这两个字面量分流渲染，改名会静默让通道出现在平台网格里。
        assert_eq!(PlatformKind::Platform.as_str(), "platform");
        assert_eq!(PlatformKind::Transport.as_str(), "transport");
        let json = serde_json::to_string(&builtin_matrix()).expect("序列化");
        assert!(json.contains(r#""kind":"platform""#));
        assert!(json.contains(r#""kind":"transport""#));
    }

    #[test]
    fn find_returns_none_for_unknown() {
        assert!(find("huya").is_none());
        assert_eq!(find("baoyu").unwrap().name, "鲍鱼盒子");
    }

    /// `23§1` 只登记了 4 个平台（agora 属媒体面），矩阵可以有第 5 个。
    #[test]
    fn documented_table_covers_the_four_registered_platforms() {
        let d = documented_priorities();
        assert_eq!(d.len(), 4);
        for (id, _) in &d {
            assert!(find(id).is_some(), "{id} 在文档里但不在矩阵里");
        }
    }

    #[test]
    fn immediate_platforms_are_the_first_batch() {
        let m = builtin_matrix();
        let imm: Vec<_> = m
            .iter()
            .filter(|c| c.is_immediate())
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(
            imm,
            vec!["douyin", "baoyu", "duocai", "stripchat", "agora", "generic"]
        );
    }
}
