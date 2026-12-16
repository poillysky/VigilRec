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

/// 平台字段描述（前端据此按统一模板渲染表单控件）。
///
/// 同一套模板覆盖所有平台：字段按 `section` 归组（账号/播放/连接/扩展）、
/// `label` 提供统一中文名、`secret` 标记需要遮挡与眼睛开关的凭据字段。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlatformField {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    pub default: String,
    /// 中文标签（前端唯一来源，不再维护 key→label 字典）。
    pub label: String,
    /// 分组：`account` 账号与凭据 / `playback` 播放参数 / `connection` 网络连接 / `extension` 扩展。
    pub section: String,
    /// 是否敏感字段（遮挡显示 + 眼睛回读）。
    pub secret: bool,
    /// 输入占位提示（空则前端按类型给默认提示）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    /// 下拉选项统一中文标签（value → label），前端不再维护选项字典。
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub option_labels: std::collections::BTreeMap<String, String>,
}

/// 选项值的统一中文标签（全平台共用一套词表）。
fn option_label(v: &str) -> Option<&'static str> {
    Some(match v {
        "origin" => "原画",
        "uhd" => "超高清",
        "hd" => "高清",
        "sd" => "标清",
        "ld" => "流畅",
        "150Kbps" => "150K",
        "400Kbps" => "400K",
        "1.2Mbps" => "1.2M",
        "2Mbps" => "2M",
        "3Mbps" => "3M",
        "sound" => "纯音频",
        "h264" => "H.264（兼容最好）",
        "h265" => "H.265（更省带宽）",
        "auto" => "自动",
        "en-US" => "英文 en-US",
        "zh-CN" => "中文 zh-CN",
        "true" => "优先取高",
        "false" => "优先取低",
        "0" => "不限制",
        "2160" => "2160p",
        "1440" => "1440p",
        "1080" => "1080p",
        "720" => "720p",
        "540" => "540p",
        "480" => "480p",
        "360" => "360p",
        "240" => "240p",
        _ => return None,
    })
}

/// 统一登录能力描述（前端「账号与登录」模板唯一依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PlatformAuth {
    /// `account` 账号密码登录 / `cookie` Cookie 登录 / `guest` 仅游客 / `none` 免登录
    pub mode: &'static str,
    pub state: bool,
    pub login: bool,
    pub guest: bool,
    pub credential: bool,
}

impl PlatformAuth {
    pub fn none() -> Self {
        Self {
            mode: "none",
            state: false,
            login: false,
            guest: false,
            credential: false,
        }
    }
}

/// 字段 key 的统一元数据（label / section / secret）。
fn field_meta(key: &str) -> (String, String, bool) {
    let (label, section, secret) = match key {
        "quality" => ("画质", "playback", false),
        "preferred_codec" => ("编码", "playback", false),
        "language" => ("语言", "playback", false),
        "prefers_higher_resolution" => ("画质回退方向", "playback", false),
        "host" => ("接口域名", "connection", false),
        "app_id" => ("应用 ID", "connection", false),
        "username" => ("账号", "account", false),
        "password" => ("密码", "account", true),
        "cookie" => ("Cookie", "account", true),
        "mouflon_keys" => ("解密密钥", "extension", true),
        "guest_auto_reswitch" => ("游客自动换号", "extension", false),
        "reswitch_window_sec" => ("换号冷却（秒）", "extension", false),
        "rate_limit_sec" => ("观看不足退避（秒）", "extension", false),
        _ => (key, "extension", false),
    };
    (label.to_string(), section.to_string(), secret)
}

impl PlatformField {
    fn with_meta_defaults(mut self) -> Self {
        let (label, section, secret) = field_meta(&self.key);
        self.label = label;
        self.section = section;
        self.secret = secret;
        self.option_labels = self
            .options
            .iter()
            .filter_map(|o| option_label(o).map(|l| (o.clone(), l.to_string())))
            .collect();
        self
    }

    fn select(key: &str, options: &[&str], default: &str) -> Self {
        Self {
            key: key.into(),
            kind: "select".into(),
            options: options.iter().map(|s| s.to_string()).collect(),
            default: default.into(),
            label: String::new(),
            section: String::new(),
            secret: false,
            placeholder: String::new(),
            option_labels: std::collections::BTreeMap::new(),
        }
        .with_meta_defaults()
    }
    fn text(key: &str) -> Self {
        Self {
            key: key.into(),
            kind: "text".into(),
            options: vec![],
            default: String::new(),
            label: String::new(),
            section: String::new(),
            secret: false,
            placeholder: String::new(),
            option_labels: std::collections::BTreeMap::new(),
        }
        .with_meta_defaults()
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
            label: String::new(),
            section: String::new(),
            secret: true,
            placeholder: String::new(),
            option_labels: std::collections::BTreeMap::new(),
        }
        .with_meta_defaults()
    }
    /// 多行文本（Cookie 这类整段请求头，单行输入框看不全也改不动）。
    fn text_with_default(key: &str, default: &str) -> Self {
        Self {
            key: key.into(),
            kind: "text".into(),
            options: vec![],
            default: default.into(),
            label: String::new(),
            section: String::new(),
            secret: false,
            placeholder: String::new(),
            option_labels: std::collections::BTreeMap::new(),
        }
        .with_meta_defaults()
    }

    fn textarea(key: &str) -> Self {
        Self {
            key: key.into(),
            kind: "textarea".into(),
            options: vec![],
            default: String::new(),
            label: String::new(),
            section: String::new(),
            secret: false,
            placeholder: String::new(),
            option_labels: std::collections::BTreeMap::new(),
        }
        .with_meta_defaults()
    }

    /// 覆盖默认中文标签（个别字段的选项需要区别于通用 `true/false` 词表）。
    fn with_option_labels(mut self, pairs: &[(&str, &str)]) -> Self {
        self.option_labels = pairs
            .iter()
            .map(|(v, l)| ((*v).to_string(), (*l).to_string()))
            .collect();
        self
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

/// 平台实际会产出的直播状态（结构页「直播状态」展示）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LiveStatusSpec {
    pub value: String,
    pub label: String,
    pub color: String,
}

/// 平台房间类型（如鲍鱼：免费/门票/计时/密码/等级），用于「结构」页展示。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RoomTypeSpec {
    pub value: i64,
    pub label: String,
    pub tone: String,
}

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
    /// 是否聚合平台（一个账号/入口下聚合多个子平台，如鲍鱼、多彩）。
    pub aggregator: bool,
    /// 字段 schema。
    pub fields: Vec<PlatformField>,
    /// 平台专属能力（前端据此决定入口，不再按平台名分支）。
    pub capabilities: PlatformCapabilities,
    /// 在线列表分类（空 = 该平台没有分类筛选）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_tabs: Vec<RoomTab>,
    /// 前端平台配置页的声明式附加面板：`sub_proxy` 等（见前端 PlatformEditor）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_features: Vec<String>,
    /// 平台房间类型（空 = 该平台不区分房间类型）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_types: Vec<RoomTypeSpec>,
    /// 平台实际会产出的直播状态（空 = 非监控平台 / 收流通道）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_statuses: Vec<LiveStatusSpec>,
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

    /// 统一登录能力描述（按字段 + 账号能力声明派生，避免前端拼规则）。
    pub fn auth(&self) -> PlatformAuth {
        let caps = account_caps(&self.id);
        let has_cookie = self.fields.iter().any(|f| f.key == "cookie");
        let mode = if caps.login {
            "account"
        } else if has_cookie {
            "cookie"
        } else if caps.guest {
            "guest"
        } else {
            "none"
        };
        PlatformAuth {
            mode,
            state: caps.state,
            login: caps.login,
            guest: caps.guest,
            credential: caps.credential,
        }
    }

    /// 声明平台房间类型（结构页展示）。
    pub fn with_room_types(mut self, items: &[(i64, &str, &str)]) -> Self {
        self.room_types = items
            .iter()
            .map(|(value, label, tone)| RoomTypeSpec {
                value: *value,
                label: (*label).to_string(),
                tone: (*tone).to_string(),
            })
            .collect();
        self
    }

    /// 声明平台实际会产出的直播状态（结构页展示）。
    pub fn with_live_statuses(mut self, items: &[(&str, &str)]) -> Self {
        self.live_statuses = items
            .iter()
            .map(|(value, label)| {
                let parsed = crate::types::LiveStatus::parse(value);
                let color = parsed.map(|s| s.color()).unwrap_or("slate").to_string();
                let final_label = if label.is_empty() {
                    parsed.map(|s| s.label()).unwrap_or(*value).to_string()
                } else {
                    (*label).to_string()
                };
                LiveStatusSpec {
                    value: (*value).to_string(),
                    label: final_label,
                    color,
                }
            })
            .collect();
        self
    }

    /// 标记为聚合平台（结构页展示「聚合平台」）。
    pub fn with_aggregator(mut self) -> Self {
        self.aggregator = true;
        self
    }

    /// 声明前端平台配置页的附加面板。
    pub fn with_ui_features(mut self, features: &[&str]) -> Self {
        self.ui_features = features.iter().map(|f| (*f).to_string()).collect();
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
        aggregator: false,
        fields,
        capabilities: PlatformCapabilities::default(),
        room_tabs: Vec::new(),
        ui_features: Vec::new(),
        room_types: Vec::new(),
        live_statuses: Vec::new(),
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
    let mut list = vec![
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
        // 另有 WebRTC 分支与 473 Hot51 的 RTMP 直取（`StreamPlan::Rtmp`）。
        cap(
            "baoyu",
            "鲍鱼盒子",
            PlatformForm::PrivateHls,
            &["hls", "flv", "rtmp", "webrtc"],
            true,
            Priority::P1,
            vec![
                PlatformField::text("username"),
                PlatformField::password("password"),
                // 聚合平台的接口地址是 IP:端口，换 IP 时不能靠改代码。
                PlatformField::text_with_default("host", "https://103.44.236.131:8001"),
                // 游客自动换号逻辑（1003 观看次数不足时自动换新游客号）与参数。
                PlatformField::select("guest_auto_reswitch", &["true", "false"], "true")
                    .with_option_labels(&[("true", "开启"), ("false", "关闭")]),
                PlatformField::text_with_default("reswitch_window_sec", "10"),
                PlatformField::text_with_default("rate_limit_sec", "60"),
            ],
        )
        // 鲍鱼有后端代取房间列表、代登录与专属子弹窗（docs/02、06§B7）。
        .with_capabilities(PlatformCapabilities {
            room_list: true,
            candidate_search: true,
            extra_modal: true,
            login: true,
            multi_guest: false,
        })
        .with_aggregator()
        .with_ui_features(&["sub_proxy", "kiwi_gateway"])
        .with_room_types(&[
            (0, "免费大厅", "muted"),
            (1, "门票", "amber"),
            (2, "计时", "sky"),
            (3, "密码", "violet"),
            (4, "等级", "rose"),
        ]),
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
        })
        // 鲍鱼/多彩共用 Kiwi 网关（9648/9875/8003），进阶页展示同一份全局参数。
        // 多彩是单平台（频道分类不是子平台），不标聚合平台。
        .with_ui_features(&["kiwi_gateway"])
        // 多彩房间：免费/付费（按场/按分钟）/PK（对齐候选角标 map_baoyu）。
        .with_room_types(&[
            (0, "免费", "muted"),
            (1, "付费", "amber"),
            (2, "按场", "amber"),
            (4, "按分钟", "amber"),
            (5, "PK", "violet"),
        ]),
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
                    "quality",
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
                    "quality",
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
                    "quality",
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
                    "quality",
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
                    "quality",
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
                    "quality",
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
                    "quality",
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
        // 官网 `/OInterface/getRegionList`：大洲 → 国家/地区两级分类。运行时由
        // add-model 动态源 `bigo_regions` 拉取；这里的 `BIGO_REGION_GROUPS` 仅作
        // 上游不可达时的兜底与中文名翻译字典，不再作为唯一地区清单。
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
                // 接口域名：留空回落内置 `https://live.fc2.com`。
                PlatformField::text_with_default("host", "https://live.fc2.com"),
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
    ];
    for cap in &mut list {
        cap.live_statuses = declared_live_statuses(&cap.id);
    }
    list
}

/// 每个平台**实际会产出**的直播状态（与适配器 probe/状态解析逐项对齐）。
///
/// 只列该适配器代码里真的会返回的枚举值，不能把全局 LiveStatus 词表整个
/// 塞给每个平台（抖音不会产出私秀/P2P/群秀/门票，stripchat 的在线要叫大厅）。
fn declared_live_statuses(id: &str) -> Vec<LiveStatusSpec> {
    let items: &[(&str, &str)] = match id {
        "douyin" => &[
            ("live", "在线"),
            ("offline", "离线"),
            ("unsupported", "不支持"),
            ("rate_limited", "限流中"),
            ("unknown", "未知"),
        ],
        // 鲍鱼：在线 / 离线 + 额度耗尽（1003→限流）/ 登录失效（1035→需登录）。
        "baoyu" => &[
            ("live", "在线"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
        ],
        // 多彩：探测只按半糖在线判据 / 自身 f28+f12 给出 Public / Offline。
        "duocai" => &[("live", "在线"), ("offline", "离线")],
        // 按 refs/StripchatRecorder 的 status 判定逐项区分：
        // 公开秀 / 私密秀 / 虚拟私密 / P2P / 群组秀 / 票务秀 / 计时秀 / 等待。
        "stripchat" => &[
            ("live", "公开秀"),
            ("private", "私密秀"),
            ("virtual_private", "虚拟私密"),
            ("p2p", "P2P"),
            ("group_show", "群组秀"),
            ("ticket", "票务秀"),
            ("per_minute", "计时秀"),
            ("stalled", "在线·停流"),
            ("restricted", "地区受限"),
            ("blocked", "被封禁"),
            ("rate_limited", "限流中"),
            ("idle", "等待"),
            ("offline", "离线"),
            ("not_found", "账号不存在"),
            ("unknown", "未知"),
        ],
        "chaturbate" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("restricted", "受限"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
            ("unknown", "未知"),
        ],
        "cam4" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("restricted", "受限"),
            ("stalled", "在线·停流"),
            ("offline", "离线"),
            ("not_found", "账号不存在"),
            ("unknown", "未知"),
        ],
        "camsoda" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
            ("not_found", "账号不存在"),
            ("unknown", "未知"),
        ],
        "amateurtv" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("stalled", "在线·停流"),
            ("offline", "离线"),
            ("not_found", "账号不存在"),
            ("unknown", "未知"),
        ],
        "pandatv" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("ticket", "门票"),
            ("point", "积分"),
            ("restricted", "受限"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("stalled", "在线·停流"),
            ("offline", "离线"),
            ("not_found", "账号不存在"),
            ("unknown", "未知"),
        ],
        "soop" => &[
            ("live", "在线"),
            ("private", "私秀"),
            ("restricted", "受限"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
            ("unknown", "未知"),
        ],
        "bigo" => &[
            ("live", "在线"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
            ("unknown", "未知"),
        ],
        "fc2" => &[
            ("live", "在线"),
            ("ticket", "门票"),
            ("point", "积分"),
            ("stalled", "在线·停流"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("offline", "离线"),
            ("unknown", "未知"),
        ],
        "generic" => &[
            ("live", "在线"),
            ("offline", "离线"),
            ("restricted", "受限"),
            ("auth_required", "需登录"),
            ("rate_limited", "限流中"),
            ("unknown", "未知"),
        ],
        _ => &[],
    };
    let out: Vec<LiveStatusSpec> = items
        .iter()
        .map(|(value, label)| {
            let parsed = crate::types::LiveStatus::parse(value);
            let color = parsed.map(|s| s.color()).unwrap_or("slate").to_string();
            LiveStatusSpec {
                value: (*value).to_string(),
                label: (*label).to_string(),
                color,
            }
        })
        .collect();
    // 只保留平台适配器实际产出的状态：引擎级派生状态（如长期离线）不属于平台结构，
    // 不在这里重复列出。
    out
}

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
        "fc2" => Some(crate::adapters::fc2::HOST_DEFAULT),
        _ => None,
    }
}

/// Agora 签名自检使用的示例来源：`(平台 id, 子平台 id)`（半糖 449）。
pub fn agora_sign_test_source() -> (&'static str, i64) {
    ("baoyu", 449)
}

/// 封面名字索引 rebuild 的额外预热来源：`(平台 id, 子平台 id)`。
///
/// 放在平台声明层，避免 `httpd::cover_cache` 硬编码平台名与子平台号。
pub fn cover_warmup_sources() -> Vec<(&'static str, String)> {
    vec![("baoyu", "449".to_string())]
}

/// 该平台支持的账号能力（不做网络请求；与能力矩阵同源声明）。
///
/// 与 [`PlatformCapabilities::login`] 互补：`login` 只表示「需要登录区」，
/// 这里细化到「能否查状态 / 能否账号登录 / 能否切游客 / 是否展示账密表单」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccountCaps {
    pub state: bool,
    pub login: bool,
    pub guest: bool,
    pub credential: bool,
}

/// 查询平台账号能力声明（唯一真相，平台登录 UI 与 `platform_ops` 共用）。
pub fn account_caps(platform: &str) -> AccountCaps {
    match platform.trim().to_ascii_lowercase().as_str() {
        "baoyu" => AccountCaps {
            state: true,
            login: true,
            guest: true,
            credential: true,
        },
        // 多彩只有游客身份（无账号密码表单）；login 操作按游客登录复用。
        "duocai" => AccountCaps {
            state: true,
            login: false,
            guest: true,
            credential: false,
        },
        "pandatv" | "soop" => AccountCaps {
            state: true,
            login: true,
            guest: false,
            credential: true,
        },
        _ => AccountCaps::default(),
    }
}

/// 按 id 取能力条目。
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

    #[test]
    fn platform_fields_carry_unified_template_metadata() {
        let sections = ["account", "playback", "connection", "extension"];
        for cap in builtin_matrix() {
            for f in &cap.fields {
                assert!(!f.label.is_empty(), "{}:{} 缺 label", cap.id, f.key);
                assert!(
                    sections.contains(&f.section.as_str()),
                    "{}:{} 非法 section {}",
                    cap.id,
                    f.key,
                    f.section
                );
            }
            if let Some(f) = cap.fields.iter().find(|f| f.key == "cookie") {
                assert!(f.secret, "{} cookie 必须标记 secret", cap.id);
            }
        }
    }

    #[test]
    fn aggregator_platforms_are_flagged() {
        // 只有鲍鱼是聚合平台（子平台聚合）；多彩只有频道分类，不算聚合平台。
        assert!(find("baoyu").unwrap().aggregator);
        assert!(!find("duocai").unwrap().aggregator);
        for cap in builtin_matrix() {
            if cap.id != "baoyu" {
                assert!(!cap.aggregator, "{} 不是聚合平台", cap.id);
            }
        }
        // 鲍鱼除 HLS/FLV/WebRTC 外还有 473 Hot51 的 RTMP 直取。
        let baoyu = find("baoyu").unwrap();
        assert!(baoyu.protocols.iter().any(|p| p == "rtmp"), "缺少 rtmp");
    }

    #[test]
    fn room_types_are_declared_per_platform() {
        let b = find("baoyu").unwrap();
        assert_eq!(b.room_types.len(), 5);
        assert_eq!(b.room_types[1].label, "门票");
        assert!(find("stripchat").unwrap().room_types.is_empty());
    }

    #[test]
    fn live_statuses_are_actual_per_platform() {
        let douyin = find("douyin").unwrap();
        let vals: Vec<&str> = douyin
            .live_statuses
            .iter()
            .map(|s| s.value.as_str())
            .collect();
        assert!(vals.contains(&"live"));
        assert!(vals.contains(&"unsupported"));
        assert!(!vals.contains(&"private"));
        assert!(!vals.contains(&"ticket"));

        let strip = find("stripchat").unwrap();
        assert!(strip
            .live_statuses
            .iter()
            .any(|s| s.value == "live" && s.label == "公开秀"));
        assert!(strip
            .live_statuses
            .iter()
            .any(|s| s.value == "group_show" && s.label == "群组秀"));
        assert!(strip
            .live_statuses
            .iter()
            .any(|s| s.value == "virtual_private" && s.label == "虚拟私密"));
        assert!(strip
            .live_statuses
            .iter()
            .any(|s| s.value == "per_minute" && s.label == "计时秀"));
        assert!(strip.live_statuses.iter().any(|s| s.value == "blocked"));
        assert!(strip.live_statuses.iter().any(|s| s.value == "restricted"));

        let fc2 = find("fc2").unwrap();
        assert!(fc2.live_statuses.iter().any(|s| s.value == "rate_limited"));
        assert!(fc2
            .live_statuses
            .iter()
            .any(|s| s.value == "point" && s.label == "积分"));

        // 统一后的边界：generic 不判删号（404/410 落 unknown），不能挂 not_found；
        // pandatv 扣币房与 FC2 同样暴露「积分/限流中」；bigo 需登录/限流中落状态。
        let generic = find("generic").unwrap();
        assert!(!generic.live_statuses.iter().any(|s| s.value == "not_found"));
        let pandatv = find("pandatv").unwrap();
        assert!(pandatv
            .live_statuses
            .iter()
            .any(|s| s.value == "point" && s.label == "积分"));
        assert!(pandatv
            .live_statuses
            .iter()
            .any(|s| s.value == "rate_limited"));
        let bigo = find("bigo").unwrap();
        assert!(bigo
            .live_statuses
            .iter()
            .any(|s| s.value == "auth_required"));
        assert!(bigo.live_statuses.iter().any(|s| s.value == "rate_limited"));

        let duocai = find("duocai").unwrap();
        assert!(duocai.room_types.iter().any(|t| t.label == "PK"));
        assert_eq!(find("agora").unwrap().live_statuses.len(), 0);
        for cap in builtin_matrix() {
            if cap.kind == PlatformKind::Transport {
                continue;
            }
            assert!(
                !cap.live_statuses.is_empty(),
                "{}: 缺少实际直播状态声明",
                cap.id
            );
            for s in &cap.live_statuses {
                assert!(crate::types::LiveStatus::parse(&s.value).is_some());
            }
        }
    }

    #[test]
    fn platform_auth_mode_drives_unified_login_template() {
        assert_eq!(find("baoyu").unwrap().auth().mode, "account");
        assert_eq!(find("pandatv").unwrap().auth().mode, "account");
        assert_eq!(find("soop").unwrap().auth().mode, "account");
        assert_eq!(find("stripchat").unwrap().auth().mode, "cookie");
        assert_eq!(find("fc2").unwrap().auth().mode, "cookie");
        assert_eq!(find("douyin").unwrap().auth().mode, "cookie");
        assert_eq!(find("duocai").unwrap().auth().mode, "guest");
        assert_eq!(find("generic").unwrap().auth().mode, "none");
        assert_eq!(find("agora").unwrap().auth().mode, "none");
    }

    #[test]
    fn field_options_carry_unified_labels() {
        let strip = find("stripchat").unwrap();
        let res = strip.fields.iter().find(|f| f.key == "quality").unwrap();
        assert_eq!(
            res.option_labels.get("1080").map(String::as_str),
            Some("1080p")
        );
        let douyin = find("douyin").unwrap();
        let q = douyin.fields.iter().find(|f| f.key == "quality").unwrap();
        assert_eq!(
            q.option_labels.get("origin").map(String::as_str),
            Some("原画")
        );
    }

    #[test]
    fn account_caps_are_declared_for_login_platforms_only() {
        for p in ["baoyu", "pandatv", "soop"] {
            let c = account_caps(p);
            assert!(c.state && c.login && c.credential, "{p}");
            assert_eq!(c.guest, p == "baoyu", "{p}");
        }
        let d = account_caps("duocai");
        assert!(d.state && d.guest && !d.login && !d.credential);
        for p in [
            "chaturbate",
            "cam4",
            "camsoda",
            "amateurtv",
            "stripchat",
            "fc2",
            "bigo",
            "douyin",
            "generic",
            "agora",
        ] {
            assert_eq!(account_caps(p), AccountCaps::default(), "{p}");
        }
        for cap in builtin_matrix() {
            assert_eq!(
                account_caps(&cap.id).state,
                cap.capabilities.login,
                "{}: account_caps.state 必须与 capabilities.login 一致",
                cap.id
            );
        }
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
            "fc2",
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
