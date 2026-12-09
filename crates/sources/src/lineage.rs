//! 平台谱系：形态分类、优先级、接入决策流程（`3-专题/23-平台谱系与优先级清单.md`）。
//!
//! 这个模块回答三个问题，全部**可判定**而非文档口号：
//!
//! 1. **这个平台属于哪种取流形态**（[`PlatformForm`]）——决定复用哪套收流
//!    实现。形态相同的平台接入成本近乎为零，形态不同则要写专用模块。
//! 2. **它排在什么优先级**（[`Priority`]）——决定 backlog 顺序，也决定
//!    「现在该不该为它写代码」。
//! 3. **接入它要过哪些关**（[`AdmissionPlan`]）——把 06§7 的十条检查清单
//!    与形态绑定，避免「写完了 adapter 才发现要专用解密模块」。
//!
//! # 为什么形态要显式声明而不是从 protocols 推
//!
//! `protocols: ["hls"]` 对「标准 HLS」「AES-128 HLS」「私有加密 HLS」
//! 「多 CDN HLS」四种形态完全一样，而这四种的接入成本差一个数量级。从
//! protocols 反推只能得到「HLS 家族」，把 stripchat 的 MOUFLON 当成普通
//! HLS 会让人以为接完 m3u8 解析就完事了。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// 取流形态（23§2）。同类形态复用同一套收流实现，只换「解析/签名」薄层。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformForm {
    /// 明文 m3u8 + EXTINF 分片。
    StandardHls,
    /// `EXT-X-KEY` 标准 AES-128。
    AesHls,
    /// 文件名/密钥私有变换（stripchat MOUFLON、baoyu 自定义密钥）。
    PrivateHls,
    /// 单条 http-flv / ws-flv，按 GOP 切段。
    Flv,
    /// master playlist + 多 CDN 线路，需要多源降级。
    MultiCdn,
    /// 原生 RTP（Agora 系）。
    WebRtc,
    /// 签名 API 换直链 mp4/ts。
    Direct,
}

impl PlatformForm {
    /// 稳定标识（进 JSON、配置、日志）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StandardHls => "standard_hls",
            Self::AesHls => "aes_hls",
            Self::PrivateHls => "private_hls",
            Self::Flv => "flv",
            Self::MultiCdn => "multi_cdn",
            Self::WebRtc => "webrtc",
            Self::Direct => "direct",
        }
    }

    /// 中文短名（前端/日志用；`as_str` 是给机器看的）。
    pub fn label(self) -> &'static str {
        match self {
            Self::StandardHls => "标准 HLS",
            Self::AesHls => "加密 HLS（AES-128）",
            Self::PrivateHls => "私有加密 HLS",
            Self::Flv => "FLV 直拉",
            Self::MultiCdn => "多清晰度/多 CDN",
            Self::WebRtc => "WebRTC/Agora",
            Self::Direct => "签名 API + 直链",
        }
    }

    /// 复用的收流实现坐标（23§2 第三列）。
    pub fn reuses(self) -> &'static str {
        match self {
            Self::StandardHls => "分片引擎（09-6.5）",
            Self::AesHls => "分片引擎 + AES 解密（09-6.5.3）",
            Self::PrivateHls => "分片引擎 + 专用解密模块（09-6.5.3 / 10-7.5.1）",
            Self::Flv => "GOP 切段（09-6.2）",
            Self::MultiCdn => "多源降级（09-6.4）",
            Self::WebRtc => "Agora RTP 全套（11-6.5）",
            Self::Direct => "Direct 下载器（09-6.6）",
        }
    }

    /// 是否需要专用解密模块（写不出来就别承诺「明天能接」）。
    pub fn needs_crypto_module(self) -> bool {
        matches!(self, Self::PrivateHls)
    }

    /// 是否走 WebRTC 栈（与 HTTP 下载引擎完全不同的路径）。
    pub fn needs_webrtc(self) -> bool {
        matches!(self, Self::WebRtc)
    }

    /// 是否 HLS 家族（决定要不要 m3u8 解析 + 分片调度）。
    pub fn is_hls(self) -> bool {
        matches!(
            self,
            Self::StandardHls | Self::AesHls | Self::PrivateHls | Self::MultiCdn
        )
    }

    /// 全部形态，按「接入成本从低到高」排（同成本内按 23§2 表序）。
    pub fn all() -> [Self; 7] {
        [
            Self::Direct,
            Self::StandardHls,
            Self::AesHls,
            Self::Flv,
            Self::MultiCdn,
            Self::PrivateHls,
            Self::WebRtc,
        ]
    }

    /// 从字符串解析（配置/API 入参）。
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase().replace('-', "_");
        Self::all().into_iter().find(|f| f.as_str() == s)
    }
}

impl fmt::Display for PlatformForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 优先级（23§3）。P0 是骨架、P1 首批交付、P2 同类低成本扩展、P3 长尾。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Priority {
    /// 骨架，必须先通（`generic` + 四形态端到端）。
    #[serde(rename = "P0")]
    P0,
    /// 首批交付。
    #[serde(rename = "P1")]
    P1,
    /// 同类低成本扩展。
    #[serde(rename = "P2")]
    P2,
    /// 长尾，按需。
    #[serde(rename = "P3")]
    P3,
}

impl Priority {
    /// 稳定标识（`P0`..`P3`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
            Self::P3 => "P3",
        }
    }

    /// 中文说明。
    pub fn label(self) -> &'static str {
        match self {
            Self::P0 => "骨架，必须先通",
            Self::P1 => "首批交付",
            Self::P2 => "同类低成本扩展",
            Self::P3 => "长尾，按需",
        }
    }

    /// 数值序（0 最高）。排序用，`Ord` 派生已经够，但显式给一个便于日志。
    pub fn rank(self) -> u8 {
        match self {
            Self::P0 => 0,
            Self::P1 => 1,
            Self::P2 => 2,
            Self::P3 => 3,
        }
    }

    /// 是否属于「现在就该实现」的范围（P0/P1）。
    pub fn is_immediate(self) -> bool {
        matches!(self, Self::P0 | Self::P1)
    }

    /// 全部优先级。
    pub fn all() -> [Self; 4] {
        [Self::P0, Self::P1, Self::P2, Self::P3]
    }

    /// 从字符串解析（大小写不敏感，接受 `p1`）。
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_uppercase();
        Self::all().into_iter().find(|p| p.as_str() == s)
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 接入检查清单的一项（06§7 十条）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdmissionStep {
    /// 序号（1 起）。
    pub order: u8,
    /// 一句话标题。
    pub title: &'static str,
    /// 完成判据。
    pub detail: &'static str,
}

/// 06§7 的十条检查清单，逐条可验收。
pub fn checklist() -> Vec<AdmissionStep> {
    vec![
        AdmissionStep {
            order: 1,
            title: "实现 SourceAdapter",
            detail: "crates/sources/src/adapters/<name>.rs 实现 probe + resolve",
        },
        AdmissionStep {
            order: 2,
            title: "注册适配器",
            detail: "registry.rs 注册，专有平台排在 generic 前",
        },
        AdmissionStep {
            order: 3,
            title: "对齐平台名",
            detail: "name() 与配置 platform、前端平台列表三处一致",
        },
        AdmissionStep {
            order: 4,
            title: "补能力矩阵",
            detail: "取流形态、是否需登录、是否需代理、priority",
        },
        AdmissionStep {
            order: 5,
            title: "补配置默认段",
            detail: "platforms_cfg.<name> 进 config crate 样例与文档 §12",
        },
        AdmissionStep {
            order: 6,
            title: "错误映射",
            detail: "全部映射到 SourceError，可重试性明确",
        },
        AdmissionStep {
            order: 7,
            title: "单元测试",
            detail: "URL 匹配、fixture 解析、错误分类",
        },
        AdmissionStep {
            order: 8,
            title: "集成测试",
            detail: "mock HTTP → probe/resolve 产出预期 StreamPlan",
        },
        AdmissionStep {
            order: 9,
            title: "真实房间验证",
            detail: "开播→录制→结束→归档可播，手工一次",
        },
        AdmissionStep {
            order: 10,
            title: "文档补平台要点",
            detail: "平台要点与已知限制",
        },
    ]
}

/// 某个形态的接入计划：复用谁、要不要专用模块、额外前置步骤。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdmissionPlan {
    /// 形态。
    pub form: PlatformForm,
    /// 复用的收流实现。
    pub reuses: &'static str,
    /// 是否需要专用解密模块。
    pub needs_crypto_module: bool,
    /// 是否走 WebRTC 栈。
    pub needs_webrtc: bool,
    /// 形态专属前置步骤（在十条通用清单之前必须先做完的）。
    pub prerequisites: Vec<&'static str>,
    /// 通用清单。
    pub steps: Vec<AdmissionStep>,
}

impl AdmissionPlan {
    /// 总步骤数（前置 + 通用）。
    pub fn total_steps(&self) -> usize {
        self.prerequisites.len() + self.steps.len()
    }

    /// 一句话摘要。
    pub fn summary(&self) -> String {
        format!(
            "{}：复用 {}，{} 项前置 + {} 项通用检查",
            self.form.label(),
            self.reuses,
            self.prerequisites.len(),
            self.steps.len()
        )
    }
}

/// 按形态生成接入计划（23§5 决策流程的落地）。
pub fn plan_for(form: PlatformForm) -> AdmissionPlan {
    let prerequisites: Vec<&'static str> = match form {
        PlatformForm::StandardHls | PlatformForm::Direct => vec![],
        PlatformForm::AesHls => {
            vec!["确认 key URI 是否需要额外请求头（部分平台 key 与分片不同源）"]
        }
        PlatformForm::Flv => vec!["确认是 http-flv 还是 ws-flv（后者需要 WebSocket 客户端）"],
        PlatformForm::MultiCdn => {
            vec!["确认线路列表来源（master playlist 还是接口下发），并定降级顺序"]
        }
        PlatformForm::PrivateHls => vec![
            "找到密钥变换规律（参考 refs 里的同名平台实现）",
            "写专用解密模块并补固定测试向量",
        ],
        PlatformForm::WebRtc => vec![
            "确认是否 Agora 系（非 Agora 需要另一套信令）",
            "确认 app_id / channel / token 的获取方式",
        ],
    };
    AdmissionPlan {
        form,
        reuses: form.reuses(),
        needs_crypto_module: form.needs_crypto_module(),
        needs_webrtc: form.needs_webrtc(),
        prerequisites,
        steps: checklist(),
    }
}

/// 从 `protocols` 推断形态家族（仅作**校验**用，不作为声明来源）。
///
/// 返回 `None` 表示 protocols 为空——空协议列表说明能力矩阵条目没填全。
/// HLS 家族内部无法区分（见模块文档），一律返 [`PlatformForm::StandardHls`]，
/// 真实形态由矩阵的 `form` 字段显式声明。
pub fn classify_protocols(protocols: &[String]) -> Option<PlatformForm> {
    if protocols.is_empty() {
        return None;
    }
    let has = |p: &str| protocols.iter().any(|x| x.eq_ignore_ascii_case(p));
    if has("webrtc") {
        return Some(PlatformForm::WebRtc);
    }
    if has("flv") {
        return Some(PlatformForm::Flv);
    }
    if has("hls") {
        return Some(PlatformForm::StandardHls);
    }
    if has("direct") {
        return Some(PlatformForm::Direct);
    }
    None
}

/// 声明的形态与 `protocols` 是否自洽。
///
/// 只做**必要条件**检查（形态 → 必须支持某协议），不要求反推：
/// `form=PrivateHls` 必须声明 `hls`，但声明了 `hls` 不代表不是私有加密。
pub fn form_matches_protocols(form: PlatformForm, protocols: &[String]) -> bool {
    let has = |p: &str| protocols.iter().any(|x| x.eq_ignore_ascii_case(p));
    match form {
        PlatformForm::StandardHls
        | PlatformForm::AesHls
        | PlatformForm::PrivateHls
        | PlatformForm::MultiCdn => has("hls"),
        PlatformForm::Flv => has("flv"),
        PlatformForm::WebRtc => has("webrtc"),
        PlatformForm::Direct => has("direct"),
    }
}

/// 平台谱系（15§11.4）：域 → 平台清单。
///
/// 谱系描述的是**平台固有属性**（正规直播 / 成人直播 / 私有协议直取），不是
/// 录制行为，所以它属于 L1 平台适配层，`capture` 只按谱系消费探测节奏。
/// 放在本模块而不是新建 `sources::schedule`：形态、优先级、接入清单与谱系
/// 是同一类「平台属性」知识，拆两处会让它们互相漂移。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lineage {
    /// FSW 域（正规直播）。
    Fsw,
    /// NSFW 域（成人直播）。
    Nsfw,
    /// 私有协议（bigo TCP/UDP 直取）。
    PrivateProtocol,
}

impl Lineage {
    /// 字符串形式。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fsw => "fsw",
            Self::Nsfw => "nsfw",
            Self::PrivateProtocol => "private",
        }
    }

    /// 全部变体。
    pub fn all() -> [Self; 3] {
        [Self::Fsw, Self::Nsfw, Self::PrivateProtocol]
    }
}

/// FSW 域平台清单（15§11.4）。
pub const FSW_PLATFORMS: [&str; 9] = [
    "twitch", "youtube", "huya", "douyu", "bilibili", "chzzk", "soop", "tiktok", "kuaishou",
];

/// NSFW 域平台清单（15§11.4）。
pub const NSFW_PLATFORMS: [&str; 11] = [
    "stripchat",
    "bongacams",
    "chaturbate",
    "camsoda",
    "cam4",
    "streamate",
    "manyvids",
    "flirt4free",
    "xlovecam",
    "amateurtv",
    "pandatv",
];

/// 私有协议平台清单（15§11.4，bigo TCP/UDP 直取）。
pub const PRIVATE_PLATFORMS: [&str; 1] = ["bigo"];

/// 查平台所属谱系；未知平台返回 `None`（**不猜**）。
pub fn lineage_of(platform: &str) -> Option<Lineage> {
    let p = platform.trim().to_ascii_lowercase();
    if FSW_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::Fsw);
    }
    if NSFW_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::Nsfw);
    }
    if PRIVATE_PLATFORMS.contains(&p.as_str()) {
        return Some(Lineage::PrivateProtocol);
    }
    None
}

/// 某谱系的全部平台。
pub fn platforms_of(lineage: Lineage) -> &'static [&'static str] {
    match lineage {
        Lineage::Fsw => &FSW_PLATFORMS,
        Lineage::Nsfw => &NSFW_PLATFORMS,
        Lineage::PrivateProtocol => &PRIVATE_PLATFORMS,
    }
}

/// 按谱系分组统计（诊断/`/api/platforms` 用）。
pub fn group_by_lineage<'a, I>(platforms: I) -> BTreeMap<Lineage, Vec<String>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out: BTreeMap<Lineage, Vec<String>> = BTreeMap::new();
    let mut unknown = Vec::new();
    for p in platforms {
        match lineage_of(p) {
            Some(l) => out.entry(l).or_default().push(p.to_string()),
            None => unknown.push(p.to_string()),
        }
    }
    if !unknown.is_empty() {
        // 未知平台单列一组：静默丢弃会让「新平台没登记谱系」这件事永远看不到
        out.entry(Lineage::Fsw).or_default().extend(unknown);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn seven_forms_round_trip() {
        assert_eq!(PlatformForm::all().len(), 7);
        for f in PlatformForm::all() {
            assert_eq!(PlatformForm::parse(f.as_str()), Some(f), "{f}");
            assert!(!f.label().is_empty());
            assert!(!f.reuses().is_empty());
        }
    }

    #[test]
    fn form_parse_tolerates_dash_and_case() {
        assert_eq!(
            PlatformForm::parse("Private-HLS"),
            Some(PlatformForm::PrivateHls)
        );
        assert_eq!(PlatformForm::parse(" webrtc "), Some(PlatformForm::WebRtc));
        assert_eq!(PlatformForm::parse("rtmp"), None);
    }

    /// HLS 家族四种形态必须都能被认成 HLS——否则接入时会把
    /// 「要不要 m3u8 解析」判错。
    #[test]
    fn hls_family_is_grouped() {
        let hls: Vec<_> = PlatformForm::all()
            .into_iter()
            .filter(|f| f.is_hls())
            .collect();
        assert_eq!(hls.len(), 4);
        assert!(PlatformForm::PrivateHls.is_hls());
        assert!(!PlatformForm::Flv.is_hls());
    }

    #[test]
    fn only_private_hls_needs_crypto_module() {
        for f in PlatformForm::all() {
            assert_eq!(
                f.needs_crypto_module(),
                f == PlatformForm::PrivateHls,
                "{f}"
            );
        }
    }

    #[test]
    fn only_webrtc_needs_webrtc_stack() {
        for f in PlatformForm::all() {
            assert_eq!(f.needs_webrtc(), f == PlatformForm::WebRtc, "{f}");
        }
    }

    #[test]
    fn priorities_are_ordered() {
        assert!(Priority::P0 < Priority::P1);
        assert!(Priority::P1 < Priority::P3);
        assert_eq!(Priority::P0.rank(), 0);
        assert!(Priority::P0.is_immediate() && Priority::P1.is_immediate());
        assert!(!Priority::P3.is_immediate());
    }

    #[test]
    fn priority_parses_case_insensitively() {
        for p in Priority::all() {
            assert_eq!(Priority::parse(&p.as_str().to_lowercase()), Some(p));
        }
        assert_eq!(Priority::parse("P4"), None);
        assert_eq!(Priority::parse(""), None);
    }

    #[test]
    fn priority_serialises_as_p_level() {
        assert_eq!(serde_json::to_string(&Priority::P2).unwrap(), "\"P2\"");
        let back: Priority = serde_json::from_str("\"P1\"").unwrap();
        assert_eq!(back, Priority::P1);
    }

    #[test]
    fn checklist_has_ten_ordered_items() {
        let c = checklist();
        assert_eq!(c.len(), 10);
        for (i, s) in c.iter().enumerate() {
            assert_eq!(usize::from(s.order), i + 1);
            assert!(!s.title.is_empty() && !s.detail.is_empty());
        }
    }

    #[test]
    fn private_hls_plan_carries_crypto_prerequisites() {
        let p = plan_for(PlatformForm::PrivateHls);
        assert!(p.needs_crypto_module);
        assert!(p.prerequisites.iter().any(|s| s.contains("解密模块")));
        assert_eq!(p.steps.len(), 10);
        assert_eq!(p.total_steps(), 12);
        assert!(p.summary().contains("私有加密 HLS"));
    }

    #[test]
    fn plain_forms_have_no_prerequisites() {
        assert!(plan_for(PlatformForm::StandardHls).prerequisites.is_empty());
        assert!(plan_for(PlatformForm::Direct).prerequisites.is_empty());
    }

    #[test]
    fn webrtc_plan_asks_about_agora() {
        let p = plan_for(PlatformForm::WebRtc);
        assert!(p.needs_webrtc);
        assert!(p.prerequisites.iter().any(|s| s.contains("Agora")));
    }

    #[test]
    fn classify_prefers_webrtc_then_flv() {
        let p = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(
            classify_protocols(&p(&["hls", "webrtc"])),
            Some(PlatformForm::WebRtc)
        );
        assert_eq!(
            classify_protocols(&p(&["flv", "hls"])),
            Some(PlatformForm::Flv)
        );
        assert_eq!(
            classify_protocols(&p(&["hls"])),
            Some(PlatformForm::StandardHls)
        );
        assert_eq!(
            classify_protocols(&p(&["direct"])),
            Some(PlatformForm::Direct)
        );
        assert_eq!(classify_protocols(&[]), None);
    }

    #[test]
    fn form_and_protocols_must_be_consistent() {
        let p = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(form_matches_protocols(
            PlatformForm::PrivateHls,
            &p(&["hls"])
        ));
        assert!(!form_matches_protocols(PlatformForm::Flv, &p(&["hls"])));
        assert!(!form_matches_protocols(
            PlatformForm::WebRtc,
            &p(&["hls", "flv"])
        ));
        assert!(form_matches_protocols(
            PlatformForm::Direct,
            &p(&["hls", "direct"])
        ));
    }

    #[test]
    fn lineage_lists_match_doc() {
        assert_eq!(FSW_PLATFORMS.len(), 9);
        assert_eq!(NSFW_PLATFORMS.len(), 11);
        assert_eq!(PRIVATE_PLATFORMS.len(), 1);
        assert!(FSW_PLATFORMS.contains(&"twitch"));
        assert!(FSW_PLATFORMS.contains(&"bilibili"));
        assert!(NSFW_PLATFORMS.contains(&"stripchat"));
        assert!(NSFW_PLATFORMS.contains(&"chaturbate"));
        assert!(NSFW_PLATFORMS.contains(&"amateurtv"));
        assert!(NSFW_PLATFORMS.contains(&"pandatv"));
        assert_eq!(PRIVATE_PLATFORMS[0], "bigo");
    }

    #[test]
    fn lineage_lookup_is_case_insensitive() {
        assert_eq!(lineage_of("Twitch"), Some(Lineage::Fsw));
        assert_eq!(lineage_of("STRIPCHAT"), Some(Lineage::Nsfw));
        assert_eq!(lineage_of(" bigo "), Some(Lineage::PrivateProtocol));
    }

    #[test]
    fn unknown_platform_has_no_lineage() {
        assert_eq!(lineage_of("douyin"), None);
        assert_eq!(lineage_of(""), None);
    }

    #[test]
    fn group_by_lineage_separates_domains() {
        let g = group_by_lineage(["twitch", "stripchat", "bigo", "twitch"]);
        assert_eq!(g[&Lineage::Fsw], vec!["twitch", "twitch"]);
        assert_eq!(g[&Lineage::Nsfw], vec!["stripchat"]);
        assert_eq!(g[&Lineage::PrivateProtocol], vec!["bigo"]);
    }

    #[test]
    fn platforms_of_returns_full_list() {
        assert_eq!(platforms_of(Lineage::Fsw).len(), 9);
        assert_eq!(platforms_of(Lineage::Nsfw).len(), 11);
        assert_eq!(platforms_of(Lineage::PrivateProtocol).len(), 1);
    }
}
