//! L1.5 域 / Profile 层（07§4）：FSW 与 NSFW 两个世界的**聚合隔离**。
//!
//! 核心约束（07§4.3）：平台适配层（L1）只管「怎么取流」，**域策略是横切关注点**。
//! 代理、探测预算、存储根、留存、打码、轮询全部挂在 Profile 上，房间只持有
//! `profile` 名字；新增平台/新增域都是加配置，不改代码，避免 M×N 爆炸。
//!
//! 本模块负责：
//! - `ProfileConfig`：`config.yml` 里 `profiles.<id>` 的**配置结构**（一字段一键）。
//! - `ResolvedProfile`：把 profile 与全局段（`net.*` / `output.*` / `recorder.*` /
//!   `pipeline.*` / `monitor.*`）合并后的 **effective profile**，供探测/录制/落盘/
//!   后处理全链读取——全链只有这一个入口，禁止各层自己拼兜底。
//!
//! 兜底语义（07§4.2「profile 热切换只影响下一次探测/落盘」）：`resolve_profile`
//! 每次调用都基于**当前**配置快照计算，因此在录会话下一轮自然拿到新值，不打断录制。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::model::Config;

/// 域类型：FSW（游戏/娱乐）与 NSFW（成人）。
///
/// 两个域的代理、风控、限速、存储根、后处理、留存期、可用平台截然不同，
/// 代码里**不得出现 `if 成人` 这类散落分支**（07§4），一律走 profile 配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DomainKind {
    /// 游戏/娱乐域（默认）。
    #[default]
    Fsw,
    /// 成人域：独立出口 + 独立存储根 + 短留存 + 缩略图打码。
    Nsfw,
}

impl DomainKind {
    /// 小写标识（日志/事件/前端）。
    pub fn as_str(self) -> &'static str {
        match self {
            DomainKind::Fsw => "fsw",
            DomainKind::Nsfw => "nsfw",
        }
    }

    /// 是否成人域（仅用于「默认策略取值」，不用于业务分支）。
    pub fn is_nsfw(self) -> bool {
        matches!(self, DomainKind::Nsfw)
    }
}

/// 一条代理腿（07§4.1 `ProxyGroup`）：空串 = 该腿直连（显式 `no_proxy`）。
///
/// 分腿口径与 22§2.2 一致：`api`（平台接口/鉴权）、`cdn`（清单+分片）、
/// `browse`（页面/反爬）。三腿可同源也可各异。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileProxyGroup {
    /// 平台接口腿，空=直连。
    pub api: String,
    /// 清单/分片腿，空=直连。
    pub cdn: String,
    /// 页面/反爬腿，空=直连。
    pub browse: String,
    /// 封面抓取 / 成品上传腿，空=直连（或沿用 `net.proxies.upload`）。
    pub upload: String,
}

impl ProfileProxyGroup {
    /// 是否全腿为空（= 该平台完全沿用全局 `net.proxies`）。
    pub fn is_empty(&self) -> bool {
        self.api.is_empty()
            && self.cdn.is_empty()
            && self.browse.is_empty()
            && self.upload.is_empty()
    }

    /// 按用途取该腿 URL；空串表示「未覆盖，交给全局」。
    pub fn leg(&self, leg: ProfileLeg) -> &str {
        match leg {
            ProfileLeg::Api => &self.api,
            ProfileLeg::Cdn => &self.cdn,
            ProfileLeg::Browse => &self.browse,
            ProfileLeg::Upload => &self.upload,
        }
    }
}

/// 代理腿用途（全项目唯一腿定义，C12）。
///
/// `net::ProxyLeg` 是本文类型的 re-export；`sources::types::ProxyLeg` 只额外
/// 保留 `Direct`（计划级「不走代理」），映射唯一入口是
/// `sources::ProxyLeg::profile_leg()`。三腿口径与 22§2.2 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProfileLeg {
    Api,
    Cdn,
    Browse,
    /// 封面抓取 / 成品上传（Bot API、webhook 附件）。
    ///
    /// 单独成腿：上传上行慢、体积大，走 api/cdn 任一条都会把主链路拖住。
    Upload,
}

impl ProfileLeg {
    /// 全部腿（固定顺序，供日志/遍历/校验使用）。
    pub const ALL: [Self; 4] = [Self::Api, Self::Cdn, Self::Browse, Self::Upload];

    /// 配置口径名（`api` / `cdn` / `browse` / `upload`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Cdn => "cdn",
            Self::Browse => "browse",
            Self::Upload => "upload",
        }
    }

    /// 从配置串解析（大小写不敏感）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "api" => Some(Self::Api),
            "cdn" => Some(Self::Cdn),
            "browse" => Some(Self::Browse),
            "upload" => Some(Self::Upload),
            _ => None,
        }
    }
}

/// 每域探测预算（15§11.1 `ProbeBudget`）：令牌桶 + 公平队列 + 错峰 ±25%。
///
/// 0 = 沿用全局默认（`DEFAULT_MAX_INFLIGHT` / `DEFAULT_MIN_INTERVAL_MS`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeBudgetConfig {
    /// 每 profile 同时在飞的探测请求上限。
    pub max_inflight: i64,
    /// 同一 profile 两次探测的最小间隔（毫秒）。
    pub min_interval_ms: i64,
}

/// 默认每域探测并发上限（07§4.1、15§11.1）。
///
/// **默认 1 = 同一平台严格串行**：一个平台同一时刻只允许一个探测在飞，
/// 不同平台各占一个桶、互不影响（跨平台仍并行）。同一平台多房间并行探测是
/// 最容易被风控盯上的形态，需要提速时可用 `probe_budget.max_inflight` 显式放大。
pub const DEFAULT_MAX_INFLIGHT: i64 = 1;
/// 默认每域最小探测间隔（毫秒）。
pub const DEFAULT_MIN_INTERVAL_MS: i64 = 250;

/// 滚动清理策略（12§9.2，按域配置）。0 = 不限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionPolicy {
    /// 按天数：到期删（NSFW 可短、FSW 可长）。
    pub max_retain_days: i64,
    /// 按总量：域总量超配额 → LRU 淘汰最旧成品直至回到水位下（GB）。
    pub max_total_gb: i64,
    /// 按条数：单主播保留最近 N 场。
    pub max_items: i64,
    /// 只删成品不删源：优先删已归档 `suspect` 旧片（staging 在录分片绝不删）。
    pub delete_suspect_first: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_retain_days: 0,
            max_total_gb: 0,
            max_items: 0,
            delete_suspect_first: true,
        }
    }
}

/// 每域配额水位（12§9.1 `DiskWatermark`）。
///
/// 按 **staging 盘 / archive 盘**分别监测，按 **profile 域**分别配额；
/// 剩余 < `stop_pct` 触发 OOS 保护：**停新录制 + 通知**，恢复后自动续（不崩溃）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskWatermarkConfig {
    /// 剩余低于此 → 告警（默认 15%）。
    pub warn_pct: i64,
    /// 剩余低于此 → 停止新录制 / OOS 保护（默认 5%）。
    pub stop_pct: i64,
    /// 硬预留缓冲（字节），**任何清理策略不得侵占**（红线 10）。
    pub reserve_bytes: i64,
}

impl Default for DiskWatermarkConfig {
    fn default() -> Self {
        Self {
            warn_pct: 15,
            stop_pct: 5,
            reserve_bytes: crate::units::gb_to_bytes(5) as i64,
        }
    }
}

/// NSFW 敏感内容守卫（14§10.5）。FSW 域默认全关。
///
/// 布尔用 `Option` 以区分「没写」（按 kind 取默认）与「写了 false」（显式关闭）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NsfwGuardConfig {
    /// 缩略图/预览打码（`ffmpeg -vf boxblur`）。
    pub blur_thumbnails: Option<bool>,
    /// 采样缩略图时跳过纯黑/纯肤色占比过高的帧。
    pub skip_sensitive_frames: Option<bool>,
    /// 打码强度（boxblur 半径），0 = 用默认。
    pub blur_radius: i64,
    /// 前端默认折叠、需二次确认才展示原图。
    pub require_confirm: Option<bool>,
}

/// 单个平台的覆盖项：留空 / 0 = **跟随通用配置**。
///
/// 为什么不把整个 `ProfileConfig` 复制一份给平台：绝大多数平台不需要任何覆盖，
/// 复制一份意味着「改通用值后所有平台都不跟」，而用户真正想要的恰恰相反——
/// 只有个别平台（风控严、要单独走盘）才需要例外。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlatformOverride {
    /// 该平台站点类型；`None` = 跟随通用 `kind`。
    ///
    /// 必须可覆盖：`kind` 决定 NSFW 策略默认值与归档标记，而它天然是
    /// **平台属性**——抖音是常规域、Stripchat 是成人域，不可能共用一个值。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<DomainKind>,
    /// 该平台基础轮询秒数；0 = 跟随通用 `poll_base_sec`（再空则跟 `recorder.interval`）。
    pub poll_base_sec: i64,
    /// 该平台独立存储根；空 = 跟随通用 `storage_root`（再空则跟 `output.*`）。
    ///
    /// 真实用途：把某个平台的成品落到另一块盘（大流量平台单独盘、NSFW 平台落加密卷）。
    /// 展开后同样是 `<root>/staging` 与 `<root>/archive`，与通用根同一套规则。
    pub storage_root: String,
    /// 该平台探测并发上限；0 = 跟随通用 `probe_budget.max_inflight`。
    ///
    /// 风控严的平台（抖音要签名、Stripchat 会 403）调低到 1~2，避免同 IP 高频被拦。
    pub probe_max_inflight: i64,
    /// 该平台最小探测间隔（毫秒）；0 = 跟随通用 `probe_budget.min_interval_ms`。
    pub probe_min_interval_ms: i64,
}

impl PlatformOverride {
    /// 是否一项都没覆盖（用于前端显示「跟随通用」与后端跳过无用分支）。
    pub fn is_empty(&self) -> bool {
        self.kind.is_none()
            && self.poll_base_sec <= 0
            && self.storage_root.trim().is_empty()
            && self.probe_max_inflight <= 0
            && self.probe_min_interval_ms <= 0
    }
}

/// 单个域的 Profile 配置（07§4.1）。
///
/// 字段是**策略**，不含任何平台实现细节；平台 adapter 永远读不到这里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileConfig {
    /// 域类型：fsw / nsfw。
    pub kind: DomainKind,
    /// 每平台独立代理腿（键 = 平台名，如 stripchat）；未列出的平台沿用全局。
    pub platform_proxies: BTreeMap<String, ProfileProxyGroup>,
    /// 每平台覆盖的通用参数（键 = 平台名）；未列出的平台全部跟随通用。
    pub platform_overrides: BTreeMap<String, PlatformOverride>,
    /// 每域探测速率/并发上限（15§11.1）。
    pub probe_budget: ProbeBudgetConfig,
    /// 该域独立存储根；空 = 沿用 `output.staging` / `output.archive`。
    /// NSFW 可指向加密卷/独立盘，物理隔离（07§4.2）。
    pub storage_root: String,
    /// 滚动清理策略（12§9.2）。
    pub retention: RetentionPolicy,
    /// 该域配额水位（12§9.1）。
    pub disk_watermark: DiskWatermarkConfig,
    /// 指向该域后处理 DAG 模板；空 = 沿用全局 `pipeline`。
    pub pipeline_ref: String,
    /// 缩略图打码/敏感帧策略（14§10.5）。
    pub nsfw_guard: NsfwGuardConfig,
    /// 该域基础轮询秒数；0 = 沿用 `recorder.interval`。
    pub poll_base_sec: i64,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            kind: DomainKind::Fsw,
            platform_proxies: BTreeMap::new(),
            platform_overrides: BTreeMap::new(),
            probe_budget: ProbeBudgetConfig::default(),
            storage_root: String::new(),
            retention: RetentionPolicy::default(),
            disk_watermark: DiskWatermarkConfig::default(),
            pipeline_ref: String::new(),
            nsfw_guard: NsfwGuardConfig::default(),
            poll_base_sec: 0,
        }
    }
}

/// 默认 profile 名：房间未指定 `profile` 时落这里。
pub const DEFAULT_PROFILE_ID: &str = "default";

/// 合并后的 **effective profile**：全链（探测/录制/落盘/后处理/清理）唯一读入口。
///
/// 所有字段都已是**可直接使用的具体值**（全局兜底已展开），消费方不再二次判空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProfile {
    /// profile 名（配置键；内置默认时为 `default`）。
    pub id: String,
    /// 域类型。
    pub kind: DomainKind,
    /// 平台接口腿（已展开全局兜底；空串 = 直连）。
    pub proxy_api: String,
    /// 清单/分片腿。
    pub proxy_cdn: String,
    /// 页面/反爬腿。
    pub proxy_browse: String,
    /// 封面/上传腿。
    pub proxy_upload: String,
    /// 平台级逐腿覆盖（键 = 平台名，值 = 该平台的三腿覆盖，空串 = 该腿不覆盖）。
    ///
    /// **不展开进上面三个字段**：一个 profile 可以同时覆盖多个平台，展开成单值
    /// 就丢了「哪个平台用哪条腿」。取值一律走 [`Self::proxy_for`]。
    pub platform_proxies: BTreeMap<String, ProfileProxyGroup>,
    /// 平台级覆盖的通用参数（键 = 平台名）；取值一律走 [`Self::poll_base_sec_for`]。
    pub platform_overrides: BTreeMap<String, PlatformOverride>,
    /// 探测并发上限（已展开默认值）。
    pub probe_max_inflight: i64,
    /// 最小探测间隔毫秒（已展开默认值）。
    pub probe_min_interval_ms: i64,
    /// staging 根目录（域隔离后；多根时为第一根）。
    pub staging_root: String,
    /// 该域可用的全部 staging 根（非空，首项即 `staging_root`）。
    pub staging_roots: Vec<String>,
    /// 是否由 profile 显式声明了 `storage_root`。
    ///
    /// false 表示沿用全局 `output.*`（可能含 `output.staging_roots`），此时
    /// [`Self::storage_roots_for`] 返回空串让调用方保留全局布局，不能把多根
    /// 收窄成单根。
    pub explicit_storage_root: bool,
    /// archive 根目录（域隔离后）。
    pub archive_root: String,
    /// 滚动清理策略。
    pub retention: RetentionPolicy,
    /// 配额水位。
    pub disk_watermark: DiskWatermarkConfig,
    /// 后处理 DAG 模板名；空 = 沿用全局。
    pub pipeline_ref: String,
    /// 缩略图打码（已按 kind 展开）。
    pub nsfw_blur_thumbnails: bool,
    /// 敏感帧跳过（已按 kind 展开）。
    pub nsfw_skip_sensitive_frames: bool,
    /// 打码半径（已展开默认值）。
    pub nsfw_blur_radius: i64,
    /// 展示需二次确认（已按 kind 展开）。
    pub nsfw_require_confirm: bool,
    /// 该域基础轮询秒数（已展开 `recorder.interval`）。
    pub poll_base_sec: i64,
}

/// 默认打码半径（`boxblur` luma/chroma radius）。
pub const DEFAULT_BLUR_RADIUS: i64 = 12;

impl ResolvedProfile {
    /// 某平台在某腿上的实际代理 URL（空串 = 该腿直连，走显式 `no_proxy`）。
    ///
    /// 解析顺序与 07§4.1 第 3 条一致：**平台级逐腿覆盖 → 回落全局腿**。
    /// 这是全链唯一取代理的入口（04§12.4 硬规则 5）：适配器与录制链都调这里，
    /// 不得自己去读 `profiles.*` 本体或 `net.proxies.*`。
    pub fn proxy_for(&self, platform: &str, leg: ProfileLeg) -> String {
        if let Some(group) = self.platform_proxies.get(platform) {
            let url = group.leg(leg).trim();
            if !url.is_empty() {
                return url.to_string();
            }
        }
        let global = match leg {
            ProfileLeg::Api => &self.proxy_api,
            ProfileLeg::Cdn => &self.proxy_cdn,
            ProfileLeg::Browse => &self.proxy_browse,
            ProfileLeg::Upload => &self.proxy_upload,
        };
        global.trim().to_string()
    }

    /// 某平台实际使用的轮询基数（秒）：平台覆盖 → 通用 → `recorder.interval`。
    ///
    /// 这是全链唯一取轮询基数的入口，与 [`Self::proxy_for`] 同一套「平台优先、
    /// 通用兜底」语义。调度器按平台取它，才能让「抖音 20 秒、Stripchat 60 秒」
    /// 与「其余平台跟随通用」同时成立。
    pub fn poll_base_sec_for(&self, platform: &str) -> i64 {
        self.platform_overrides
            .get(platform)
            .map(|o| o.poll_base_sec)
            .filter(|v| *v > 0)
            .unwrap_or(self.poll_base_sec)
    }

    /// 某平台实际使用的存储根 `(staging, archive)`：平台覆盖 → 域 `storage_root`。
    ///
    /// 与 [`Self::proxy_for`] 同一套语义。空串表示「沿用调用方原有的根」
    /// （`Layout::with_roots` 收到空串不覆盖）。域也没显式配 `storage_root` 时
    /// 必须回空串：全局 `output.staging_roots` 可能有多根，拿
    /// [`Self::staging_root`] 回填会把布局收窄成单根。
    pub fn storage_roots_for(&self, platform: &str) -> (String, String) {
        let own = self
            .platform_overrides
            .get(platform)
            .map(|o| o.storage_root.trim())
            .unwrap_or("");
        if !own.is_empty() {
            let root = own.trim_end_matches('/');
            return (format!("{root}/staging"), format!("{root}/archive"));
        }
        if self.explicit_storage_root {
            return (self.staging_root.clone(), self.archive_root.clone());
        }
        (String::new(), String::new())
    }

    /// 某平台实际使用的探测预算 `(max_inflight, min_interval_ms)`：平台覆盖 → 通用。
    pub fn probe_budget_for(&self, platform: &str) -> (i64, i64) {
        let ov = self.platform_overrides.get(platform);
        let inflight = ov
            .map(|o| o.probe_max_inflight)
            .filter(|v| *v > 0)
            .unwrap_or(self.probe_max_inflight);
        let interval = ov
            .map(|o| o.probe_min_interval_ms)
            .filter(|v| *v > 0)
            .unwrap_or(self.probe_min_interval_ms);
        (inflight, interval)
    }

    /// 该平台是否有任意一项独立配置（前端显示「已独立 N 项」用）。
    /// 该平台生效的站点类型：平台覆盖优先，否则通用 `kind`。
    pub fn kind_for(&self, platform: &str) -> DomainKind {
        self.platform_overrides
            .get(platform)
            .and_then(|o| o.kind)
            .unwrap_or(self.kind)
    }

    pub fn has_override(&self, platform: &str) -> bool {
        self.platform_overrides
            .get(platform)
            .map(|o| !o.is_empty())
            .unwrap_or(false)
    }

    /// 该平台是否单独覆盖了轮询基数（诊断用：区分「显式 20 秒」与「跟随通用」）。
    pub fn overrides_poll(&self, platform: &str) -> bool {
        self.platform_overrides
            .get(platform)
            .map(|o| o.poll_base_sec > 0)
            .unwrap_or(false)
    }

    /// 该域是否对某平台做了逐腿覆盖（诊断用：区分「覆盖成直连」与「没覆盖」）。
    pub fn overrides_leg(&self, platform: &str, leg: ProfileLeg) -> bool {
        self.platform_proxies
            .get(platform)
            .map(|g| !g.leg(leg).trim().is_empty())
            .unwrap_or(false)
    }
}

impl Config {
    /// 取某房间的 effective profile（07§4.2）。
    ///
    /// - `profile_id` 为空或指向不存在的 profile → 落内置 `default`（FSW 域全兜底）。
    /// - 平台级代理腿优先于全局 `net.proxies.*`；平台未覆盖的腿再回落全局。
    /// - 每次调用基于当前快照计算，天然满足「改 profile 只影响下一次探测/落盘」。
    pub fn resolve_profile(&self, profile_id: Option<&str>) -> ResolvedProfile {
        let id = profile_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_PROFILE_ID);
        let cfg = self.profiles.get(id).cloned().unwrap_or_default();
        self.build_resolved(id, &cfg)
    }

    /// 取某房间的 effective profile。
    ///
    /// 优先级：房间显式 `profile` → 平台同名 profile → `default`。平台同名
    /// profile 由 `normalize` 自动生成，使每个平台都有完整、互不影响的配置。
    pub fn resolve_room_profile(&self, room: &crate::model::RoomConfig) -> ResolvedProfile {
        if let Some(id) = room
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self.resolve_profile(Some(id));
        }
        if self.profiles.contains_key(&room.platform) {
            return self.resolve_profile(Some(room.platform.as_str()));
        }
        self.resolve_profile(None)
    }

    /// 某平台在某 profile 下应使用的代理腿（已展开全局兜底）。
    ///
    /// 这是平台适配器**唯一**允许的取代理入口：adapter 只读 `platforms_cfg.*`
    /// 与这里给出的腿，不读 `profiles.*` 本体（保持 L1 无域策略）。
    pub fn profile_proxy_for(
        &self,
        profile_id: Option<&str>,
        platform: &str,
        leg: ProfileLeg,
    ) -> String {
        // 单一真相源：解析交给 `ResolvedProfile::proxy_for`，这里只做一次
        // profile 解析。两处各写一遍「先平台后全局」迟早分叉——一处改了
        // trim 口径另一处没改，就会出现「诊断显示 A 腿、实际走 B 腿」。
        self.resolve_profile(profile_id).proxy_for(platform, leg)
    }

    /// 全局代理腿（`net.proxies.*`，空则回落旧 `proxy.url` 白名单语义）。
    fn global_leg(&self, leg: ProfileLeg) -> String {
        let direct = match leg {
            ProfileLeg::Api => &self.net.proxies.api,
            ProfileLeg::Cdn => &self.net.proxies.cdn,
            ProfileLeg::Browse => &self.net.proxies.browse,
            ProfileLeg::Upload => &self.net.proxies.upload,
        };
        direct.clone()
    }

    /// 把 profile 配置与全局段合并成 effective profile。
    fn build_resolved(&self, id: &str, p: &ProfileConfig) -> ResolvedProfile {
        // 存储根：profile 指定则域隔离到 `<root>/staging`、`<root>/archive`；
        // 未指定则继承全局多根（`output.staging_roots` 非空时优先）。
        let explicit_storage_root = !p.storage_root.trim().is_empty();
        let (staging_root, staging_roots, archive_root) = if explicit_storage_root {
            let root = p.storage_root.trim().trim_end_matches('/').to_string();
            let staging = format!("{root}/staging");
            (staging.clone(), vec![staging], format!("{root}/archive"))
        } else {
            let mut roots = self.output.staging_roots.clone();
            if roots.is_empty() {
                roots.push(self.output.staging.clone());
            }
            (roots[0].clone(), roots, self.output.archive.clone())
        };

        // 探测预算：0 展开为默认。
        let probe_max_inflight = if p.probe_budget.max_inflight > 0 {
            p.probe_budget.max_inflight
        } else {
            DEFAULT_MAX_INFLIGHT
        };
        let probe_min_interval_ms = if p.probe_budget.min_interval_ms > 0 {
            p.probe_budget.min_interval_ms
        } else {
            DEFAULT_MIN_INTERVAL_MS
        };

        // 打码策略：未写时按域取默认（NSFW 开、FSW 关）。
        let nsfw = p.kind.is_nsfw();
        let nsfw_blur_thumbnails = p.nsfw_guard.blur_thumbnails.unwrap_or(nsfw);
        let nsfw_skip_sensitive_frames = p.nsfw_guard.skip_sensitive_frames.unwrap_or(nsfw);
        let nsfw_require_confirm = p.nsfw_guard.require_confirm.unwrap_or(nsfw);
        let nsfw_blur_radius = if p.nsfw_guard.blur_radius > 0 {
            p.nsfw_guard.blur_radius
        } else {
            DEFAULT_BLUR_RADIUS
        };

        // 轮询：0 展开为全局 `recorder.interval`。
        let poll_base_sec = if p.poll_base_sec > 0 {
            p.poll_base_sec
        } else {
            self.recorder.interval
        };

        ResolvedProfile {
            id: id.to_string(),
            kind: p.kind,
            proxy_api: self.global_leg(ProfileLeg::Api),
            proxy_cdn: self.global_leg(ProfileLeg::Cdn),
            proxy_browse: self.global_leg(ProfileLeg::Browse),
            proxy_upload: self.global_leg(ProfileLeg::Upload),
            platform_proxies: p.platform_proxies.clone(),
            platform_overrides: p.platform_overrides.clone(),
            probe_max_inflight,
            probe_min_interval_ms,
            staging_root,
            staging_roots,
            explicit_storage_root,
            archive_root,
            retention: p.retention.clone(),
            // 磁盘水位是**全机标准**，不分平台：统一取 `default` profile 的值，
            // 各平台 profile 自己的 `disk_watermark` 不再生效（字段保留以兼容配置）。
            disk_watermark: self
                .profiles
                .get(DEFAULT_PROFILE_ID)
                .map(|d| d.disk_watermark.clone())
                .unwrap_or_else(|| p.disk_watermark.clone()),
            pipeline_ref: p.pipeline_ref.clone(),
            nsfw_blur_thumbnails,
            nsfw_skip_sensitive_frames,
            nsfw_blur_radius,
            nsfw_require_confirm,
            poll_base_sec,
        }
    }

    /// 内置默认 profile（`default`，FSW 全兜底），供 normalize 落盘用。
    pub fn default_profile() -> ProfileConfig {
        ProfileConfig::default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::from_str;

    #[test]
    fn missing_profile_falls_back_to_default() {
        let c = from_str("recorder:\n  interval: 25\n").unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.id, DEFAULT_PROFILE_ID);
        assert_eq!(r.kind, DomainKind::Fsw);
        assert_eq!(
            r.poll_base_sec, 25,
            "未配 profile 时轮询沿用 recorder.interval"
        );
        assert!(!r.nsfw_blur_thumbnails, "FSW 域默认不打码");
        assert_eq!(r.staging_root, c.output.staging);
        assert_eq!(r.probe_max_inflight, DEFAULT_MAX_INFLIGHT);
    }

    #[test]
    fn nsfw_profile_isolates_storage_and_enables_guard() {
        let c = from_str(
            "profiles:\n  nsfw-adult:\n    kind: nsfw\n    storage_root: /data/nsfw\n    poll_base_sec: 40\n    retention:\n      max_retain_days: 7\n",
        )
        .unwrap();
        let r = c.resolve_profile(Some("nsfw-adult"));
        assert_eq!(r.kind, DomainKind::Nsfw);
        assert_eq!(r.staging_root, "/data/nsfw/staging");
        assert_eq!(r.archive_root, "/data/nsfw/archive");
        assert_eq!(r.poll_base_sec, 40);
        assert_eq!(r.retention.max_retain_days, 7);
        assert!(r.nsfw_blur_thumbnails, "NSFW 域默认打码");
        assert!(r.nsfw_require_confirm, "NSFW 域默认二次确认");
    }

    #[test]
    fn explicit_false_overrides_nsfw_default() {
        let c = from_str(
            "profiles:\n  nsfw-x:\n    kind: nsfw\n    nsfw_guard:\n      blur_thumbnails: false\n",
        )
        .unwrap();
        let r = c.resolve_profile(Some("nsfw-x"));
        assert!(!r.nsfw_blur_thumbnails, "显式 false 必须生效");
        assert!(r.nsfw_require_confirm, "未写的项仍取 NSFW 默认");
    }

    #[test]
    fn platform_leg_overrides_global_then_falls_back() {
        let c = from_str(
            "net:\n  proxies: { api: \"http://global-api:1\", cdn: \"http://global-cdn:2\" }\nprofiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat: { cdn: \"socks5://adult-cdn:1080\" }\n",
        )
        .unwrap();
        // 平台覆盖了 cdn 腿
        assert_eq!(
            c.profile_proxy_for(Some("nsfw-adult"), "stripchat", ProfileLeg::Cdn),
            "socks5://adult-cdn:1080"
        );
        // 平台没覆盖 api 腿 → 回落全局
        assert_eq!(
            c.profile_proxy_for(Some("nsfw-adult"), "stripchat", ProfileLeg::Api),
            "http://global-api:1"
        );
        // 其他平台无覆盖 → 全部回落全局
        assert_eq!(
            c.profile_proxy_for(Some("nsfw-adult"), "douyin", ProfileLeg::Cdn),
            "http://global-cdn:2"
        );
    }

    #[test]
    fn room_profile_binding() {
        let c = from_str(
            "profiles:\n  nsfw-adult:\n    kind: nsfw\nrooms:\n  - platform: stripchat\n    url: x\n    profile: nsfw-adult\n  - platform: douyin\n    url: y\n",
        )
        .unwrap();
        assert_eq!(c.resolve_room_profile(&c.rooms[0]).id, "nsfw-adult");
        assert_eq!(
            c.resolve_room_profile(&c.rooms[1]).id,
            "douyin",
            "未显式指定 profile 的房间应使用平台同名完整 profile"
        );
    }

    #[test]
    fn platform_profile_absorbs_overrides() {
        let c = from_str(
            "profiles:\n  default:\n    poll_base_sec: 20\n    platform_overrides:\n      douyin:\n        kind: nsfw\n        poll_base_sec: 40\n        storage_root: /data/douyin\n        probe_max_inflight: 2\nplatforms_cfg:\n  douyin: {}\n  stripchat: {}\nrooms:\n  - platform: douyin\n    url: x\n",
        )
        .unwrap();

        let d = &c.profiles["douyin"];
        assert_eq!(d.kind, DomainKind::Nsfw);
        assert_eq!(d.poll_base_sec, 40);
        assert_eq!(d.storage_root, "/data/douyin");
        assert_eq!(d.probe_budget.max_inflight, 2);
        assert!(
            d.platform_overrides.is_empty(),
            "平台 profile 已是完整体，不能再保留旧覆盖表"
        );

        let s = &c.profiles["stripchat"];
        assert_eq!(s.poll_base_sec, 20, "未覆盖平台继承 default 模板");
        assert!(s.platform_overrides.is_empty());

        assert_eq!(c.resolve_room_profile(&c.rooms[0]).poll_base_sec, 40);
    }

    #[test]
    fn domain_kind_serde_lowercase() {
        let c = from_str("profiles:\n  a:\n    kind: nsfw\n  b:\n    kind: fsw\n").unwrap();
        assert_eq!(c.profiles["a"].kind, DomainKind::Nsfw);
        assert_eq!(c.profiles["b"].kind, DomainKind::Fsw);
        assert_eq!(DomainKind::Nsfw.as_str(), "nsfw");
    }

    #[test]
    fn disk_watermark_is_global() {
        let c = from_str(
            "profiles:\n  default:\n    disk_watermark:\n      warn_pct: 20\n      stop_pct: 8\n      reserve_bytes: 1073741824\n  douyin:\n    disk_watermark:\n      warn_pct: 30\n      stop_pct: 9\n      reserve_bytes: 123\n",
        )
        .unwrap();
        for id in ["default", "douyin"] {
            let r = c.resolve_profile(Some(id));
            assert_eq!(
                r.disk_watermark.warn_pct, 20,
                "水位不分平台，统一取 default"
            );
            assert_eq!(r.disk_watermark.stop_pct, 8);
            assert_eq!(r.disk_watermark.reserve_bytes, 1_073_741_824);
        }
    }

    #[test]
    fn watermark_defaults_and_reserve() {
        let c = from_str("profiles:\n  a: {}\n").unwrap();
        let r = c.resolve_profile(Some("a"));
        assert_eq!(r.disk_watermark.warn_pct, 15);
        assert_eq!(r.disk_watermark.stop_pct, 5);
        assert_eq!(r.disk_watermark.reserve_bytes, 5 * 1024 * 1024 * 1024);
    }

    #[test]
    fn unknown_profile_name_falls_back() {
        let c = from_str("profiles:\n  a: {}\n").unwrap();
        let r = c.resolve_profile(Some("does-not-exist"));
        assert_eq!(r.id, "does-not-exist");
        assert_eq!(r.kind, DomainKind::Fsw, "未知 profile 按默认域兜底");
    }

    #[test]
    fn resolved_profile_carries_platform_legs() {
        // 域级逐腿覆盖必须随 ResolvedProfile 一起出来：解析后丢弃就只剩全局腿。
        let c = from_str(
            "net:\n  proxies: {api: 'socks5://global-api:1080', cdn: 'socks5://global-cdn:1080'}\n\
             profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult-cdn:1080'\n",
        )
        .unwrap();
        let r = c.resolve_profile(Some("nsfw-adult"));
        assert_eq!(
            r.proxy_for("stripchat", ProfileLeg::Cdn),
            "socks5://adult-cdn:1080",
            "平台级覆盖优先"
        );
        assert_eq!(
            r.proxy_for("stripchat", ProfileLeg::Api),
            "socks5://global-api:1080",
            "同平台未覆盖的腿回落全局"
        );
        assert_eq!(
            r.proxy_for("douyin", ProfileLeg::Cdn),
            "socks5://global-cdn:1080",
            "未覆盖的平台整体回落全局"
        );
        assert!(r.overrides_leg("stripchat", ProfileLeg::Cdn));
        assert!(!r.overrides_leg("stripchat", ProfileLeg::Api));
        assert!(!r.overrides_leg("douyin", ProfileLeg::Cdn));
    }

    #[test]
    fn two_domains_resolve_different_legs() {
        // 这是 P0-2 的核心验收：两个域对同一平台必须解析出不同出口，
        // 否则「NSFW 域走独立代理」在实现上等于没做。
        let c = from_str(
            "profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult:1080'\n  fsw-main:\n    kind: fsw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://fsw:1080'\n",
        )
        .unwrap();
        let a = c.resolve_profile(Some("nsfw-adult"));
        let b = c.resolve_profile(Some("fsw-main"));
        assert_ne!(
            a.proxy_for("stripchat", ProfileLeg::Cdn),
            b.proxy_for("stripchat", ProfileLeg::Cdn)
        );
        // 唯一入口也要给出同一答案（不能两条路径各算各的）。
        assert_eq!(
            c.profile_proxy_for(Some("nsfw-adult"), "stripchat", ProfileLeg::Cdn),
            a.proxy_for("stripchat", ProfileLeg::Cdn)
        );
    }

    #[test]
    fn platform_override_wins_then_falls_back_to_common() {
        // 核心验收：平台配了就用自己的，没配就跟随通用——两条都不能走偏。
        let c = from_str(
            "recorder:\n  interval: 25\n\
             profiles:\n  default:\n    poll_base_sec: 40\n    platform_overrides:\n      douyin:\n        poll_base_sec: 12\n",
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.poll_base_sec_for("douyin"), 12, "平台覆盖优先");
        assert!(r.overrides_poll("douyin"));
        assert_eq!(r.poll_base_sec_for("stripchat"), 40, "未覆盖的平台跟随通用");
        assert!(!r.overrides_poll("stripchat"));
    }

    #[test]
    fn zero_platform_override_means_follow_common() {
        // 0 是「没填」而不是「每 0 秒探一次」：写 0 必须等同跟随通用。
        let c = from_str(
            "profiles:\n  default:\n    poll_base_sec: 40\n    platform_overrides:\n      douyin:\n        poll_base_sec: 0\n",
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.poll_base_sec_for("douyin"), 40);
        assert!(!r.overrides_poll("douyin"), "0 不算覆盖");
    }

    #[test]
    fn kind_override_wins_then_falls_back_to_common() {
        // 站点类型天然是平台属性：抖音常规、Stripchat 成人，通用只能兜底。
        let c = from_str(
            r#"
profiles:
  default:
    kind: fsw
    platform_overrides:
      stripchat:
        kind: nsfw
"#,
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.kind_for("stripchat"), DomainKind::Nsfw);
        assert_eq!(r.kind_for("douyin"), DomainKind::Fsw);
        // 通用本身是 nsfw 时，没覆盖的平台都跟通用。
        let c2 = from_str(
            r#"
profiles:
  default:
    kind: nsfw
"#,
        )
        .unwrap();
        assert_eq!(
            c2.resolve_profile(None).kind_for("douyin"),
            DomainKind::Nsfw
        );
    }

    #[test]
    fn kind_only_override_counts_as_configured() {
        // 只配了 kind 也算「该平台有独立配置」，否则前端计数与「恢复通用」按钮都失灵。
        let c = from_str(
            r#"
profiles:
  default:
    platform_overrides:
      stripchat:
        kind: nsfw
"#,
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert!(r.has_override("stripchat"));
        assert!(!r.has_override("douyin"));
    }

    #[test]
    fn storage_root_override_derives_staging_and_archive() {
        // 平台配了存储根 → 自己一套 staging/archive；没配 → 跟随通用。
        let c = from_str(
            r#"
output:
  staging: /data/out/staging
  archive: /data/out/archive
profiles:
  default:
    storage_root: /data/domain
    platform_overrides:
      douyin:
        storage_root: /disk2/douyin/
"#,
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(
            r.storage_roots_for("douyin"),
            (
                "/disk2/douyin/staging".to_string(),
                "/disk2/douyin/archive".to_string()
            ),
            "尾部斜杠必须被吃掉，不能拼出双斜杠"
        );
        assert_eq!(
            r.storage_roots_for("stripchat"),
            (
                "/data/domain/staging".to_string(),
                "/data/domain/archive".to_string()
            ),
            "未覆盖的平台跟随通用 storage_root"
        );
    }

    #[test]
    fn probe_budget_override_wins_per_field() {
        // 两个探测参数各自独立兜底：只配并发时，间隔仍要跟通用。
        let c = from_str(
            r#"
profiles:
  default:
    probe_budget:
      max_inflight: 4
      min_interval_ms: 250
    platform_overrides:
      douyin:
        probe_max_inflight: 1
"#,
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.probe_budget_for("douyin"), (1, 250), "并发覆盖、间隔跟随");
        assert_eq!(r.probe_budget_for("baoyu"), (4, 250), "未覆盖全部跟随通用");
    }

    #[test]
    fn has_override_detects_any_single_field() {
        let c = from_str(
            r#"
profiles:
  default:
    platform_overrides:
      douyin:
        storage_root: /x
      stripchat:
        poll_base_sec: 0
"#,
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert!(r.has_override("douyin"), "只配存储根也算独立配置");
        assert!(!r.has_override("stripchat"), "全 0 等于没配");
        assert!(!r.has_override("baoyu"), "没出现在表里");
    }

    #[test]
    fn platform_override_chains_down_to_recorder_interval() {
        // 通用也没填 → 再落到 `recorder.interval`，三级兜底必须连得上。
        let c = from_str(
            "recorder:\n  interval: 33\nprofiles:\n  default:\n    platform_overrides:\n      douyin:\n        poll_base_sec: 0\n",
        )
        .unwrap();
        let r = c.resolve_profile(None);
        assert_eq!(r.poll_base_sec_for("douyin"), 33);
    }

    #[test]
    fn blank_platform_leg_falls_back_to_global() {
        // 显式写空串 = 该腿不覆盖（不是「覆盖成直连」）——与 07§4.1 第 3 条一致。
        let c = from_str(
            "net:\n  proxies: {cdn: 'socks5://global-cdn:1080'}\n\
             profiles:\n  a:\n    platform_proxies:\n      stripchat:\n        cdn: ''\n",
        )
        .unwrap();
        let r = c.resolve_profile(Some("a"));
        assert_eq!(
            r.proxy_for("stripchat", ProfileLeg::Cdn),
            "socks5://global-cdn:1080"
        );
        assert!(!r.overrides_leg("stripchat", ProfileLeg::Cdn));
    }

    #[test]
    fn override_to_blank_global_is_direct() {
        // 全局配了代理、域里把该腿覆盖成空串：结果是全局腿（空串=不覆盖），
        // 想「强制直连」得在域里写一个显式直连值，而不是留空。
        let c =
            from_str("profiles:\n  a:\n    platform_proxies:\n      stripchat:\n        cdn: ''\n")
                .unwrap();
        let r = c.resolve_profile(Some("a"));
        assert_eq!(r.proxy_for("stripchat", ProfileLeg::Cdn), "");
        assert!(!r.overrides_leg("stripchat", ProfileLeg::Cdn));
    }
}
