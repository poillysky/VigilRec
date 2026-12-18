//! 配置数据模型：与 `config.yml` 一字段一键，字段名/语义与旧
//! `refs/girlcams/app/config.yml` **1:1**（不改名、不改语义，见红线 4）。
//!
//! 本模块只负责「结构 + serde 映射」，不含默认值/校验/归一（那些在
//! `normalize.rs` / `validate.rs`）。所有字段默认值集中由 `Default` 提供，
//! 加载时先 `Config::default()` 再 `yaml` 反序列化覆盖（缺失字段保留默认），
//! 与旧 Go `Load()`（先 Default 再 Unmarshal）行为一致。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use crate::profile::ProfileConfig;

/// 顶层配置。`#[serde(default, deny_unknown_fields)]` 让缺失的整段沿用 `Default`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub rpc: RpcConfig,
    /// 日志（`04-L0基础层` §2、`17-横切基础设施` §13.3b）：滚动 JSON 目录与保留个数。
    pub log: LogSection,
    pub proxy: ProxyConfig,
    pub output: OutputConfig,
    /// 转推（`16-L7接入层` §12.2）：把 HLS/DASH 直播转成 HTTP-FLV 实时推给播放器。
    pub relay: RelayConfig,
    /// 冷热分层（`12-L3.5磁盘生命周期` §9.4）：成品超 `hot_days` 天迁到 `cold_root`。
    /// 与 `output.*` 分开成段——`output` 与旧实现 1:1，加字段会让「配置对不上」
    /// 这条排查线索失效；冷热分层是纯增量能力。
    pub tiering: TieringConfig,
    pub recorder: RecorderConfig,
    /// 出站网络（指纹/ECH/代理分腿/限流），见 04§12.3、08-L2。
    pub net: NetConfig,
    /// HLS 取流协议专属参数，见 04§12.3、10-L3。
    pub record: RecordConfig,
    pub post: PostConfig,
    pub pipeline: PipelineConfig,
    pub monitor: MonitorConfig,
    pub alert: AlertConfig,
    /// 可观测性（`21-可观测性与Grafana` §6）：`/metrics` 导出开关与标签基数。
    pub observe: ObserveConfig,
    /// 自更新（`17-横切基础设施` §13.3、`16-L7接入层` §12.6）：工具目录、
    /// ffmpeg 镜像、二进制更新清单与替换开关。
    pub update: UpdateConfig,
    /// 平台插件（平台管理里的每个平台一份 manifest，可由 GitHub `platforms/` 目录自动更新）。
    pub plugins: PluginsConfig,
    pub agora: AgoraConfig,
    /// Kiwi 网关（鲍鱼/多彩共用：9648 主网关、9875 旧网关、8003 节点池引导）。
    pub kiwi: KiwiConfig,
    pub mouflon: MouflonConfig,
    /// Telegram MTProto 直传（`18§6.3` / N-7）：>2 GiB 成品走客户端协议。
    pub mtproto: MtProtoConfig,
    /// 域 / Profile（FSW·NSFW 聚合隔离），键 = profile 名，见 07-L1.5。
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// 键 = 平台名（baoyu/douyin/stripchat/generic...），值 = 该平台凭据与开关。
    pub platforms_cfg: BTreeMap<String, PlatformConfig>,
    /// 房间列表；持久化会写回这里。
    pub rooms: Vec<RoomConfig>,
}

/// RPC / HTTP 接入。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RpcConfig {
    /// 监听地址，如 `127.0.0.1:18080`。
    pub bind: String,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            bind: ":18080".into(),
        }
    }
}

/// 日志段（`04-L0基础层` §2）。
///
/// 只暴露两个键，其余交给 `RUST_LOG`：级别是运维临场要调的，塞进配置文件
/// 意味着改一次要热重载一次，而 tracing 的全局 subscriber 只能装一次——
/// 装好之后级别就固定了。所以级别走环境变量，配置文件只管「写不写文件、
/// 留几份」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogSection {
    /// 滚动 JSON 日志目录，空=只输出控制台。
    pub dir: String,
    /// 按 mtime 保留的日志文件个数。
    pub keep_files: usize,
}

impl Default for LogSection {
    fn default() -> Self {
        Self {
            dir: "./logs".into(),
            keep_files: 10,
        }
    }
}

impl LogSection {
    /// 转成 `obs::LogConfig`。
    pub fn to_obs(&self) -> crate::obs::LogConfig {
        crate::obs::LogConfig {
            dir: self.dir.clone(),
            keep_files: self.keep_files,
        }
    }
}

/// 出站代理。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    /// 代理 URL（仅 http/https/socks5）。
    pub url: String,
    /// 走该代理的平台白名单。
    pub platforms: Vec<String>,
}

/// 输出落盘。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    pub staging: String,
    /// 多 staging 根（可选）。非空时优先于 `staging`：按 `<platform>/<host>` 稳定
    /// 哈希把会话粘到某个根，单根满只影响落在那根上的域/房间。空 = 单根。
    pub staging_roots: Vec<String>,
    pub archive: String,
    pub container: String,
    pub keep_source: bool,
    pub min_archive_mb: i64,
    pub archive_merge_enabled: bool,
    /// 合并模式二选一，只有一个生效：
    /// - `"parts"`：按片数合并，成品严格每 `archive_merge_parts_per_group` 片一组，忽略时长/体积；
    /// - `"duration"`：按时长/体积阈值合并，用 `archive_merge_max_duration_sec` / `archive_merge_max_size_mb`。
    ///
    /// 缺省/空 → `"parts"`。
    pub archive_merge_mode: String,
    /// 按"片数"合并成品：`archive_merge_mode="parts"` 时生效，成品严格每 N 个分片合并一组
    /// （成品时长 ≈ N × 分片时长，稳定可预测）。N<=0 时退化为不封口（保留尾巴）。
    pub archive_merge_parts_per_group: i64,
    pub archive_merge_max_duration_sec: i64,
    pub archive_merge_max_size_mb: i64,
    pub archive_merge_gap_sec: i64,
    pub archive_merge_delete_parts: bool,
    /// 合并方式（显式二选一，不自动降级）：
    /// - `true`（直拼，默认）：只走归零 + `-c copy` 零转码；直拼任何一步失败直接报错、
    ///   保留源片，**不再降级重编码**；
    /// - `false`（重编）：用户显式选择 concat filter 全量重编码。
    ///
    /// 分片缺音轨不再补静音：合并侧降级为纯视频直拼（`-c copy`）并标 suspect，
    /// 录制侧仍前置拦截（见 `docs/03` §3.6）。
    pub archive_merge_copy: bool,
    /// 合并前缺片守卫（`docs/03` §4.3）：
    /// - `"off"`：不检查；
    /// - `"warn"`（默认）：缺口超阈值只记告警，继续合并；
    /// - `"block"`：缺口超阈值阻断合并，组内源片全留（不跑 ffmpeg、不删源）。
    ///
    /// 数据来源是组内各 part 的会话台账 `segment_count + missing_seqs`；台账缺失时
    /// 视为未知，守卫不触发。
    pub archive_merge_missing_guard: String,
    /// 触发守卫的缺口占比上限（缺口数 ÷ 清单声明片数）。
    ///
    /// `0` = 任何缺口都触发；`>1` 归一为 `1`。
    pub archive_merge_missing_max_ratio: f64,
    /// 合并成品的时间轴口径（`docs/03` §4.0）：
    /// - `"preserved"`（默认）：以原始直播时间轴为基座——各片 tfdt 平移到清单累计位置，
    ///   断流空洞保留，成品时长 ≈ 直播跨度，用于对账/二次剪辑（对齐 refs 的 tfdt 基座）；
    /// - `"compressed"`：每片归零后拼接，空洞压掉，成品时长 ≈ 可播时长之和（纯回看）。
    ///
    /// `archive_merge_copy=true` 时两种口径都是 `-c copy` 零转码；只有用户显式
    /// 选择 `archive_merge_copy=false` 才重编码。
    pub archive_merge_timeline: String,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            staging: "./media/staging".into(),
            staging_roots: Vec::new(),
            archive: "./media/archive".into(),
            container: "mp4".into(),
            keep_source: false,
            min_archive_mb: 0,
            archive_merge_enabled: true,
            archive_merge_mode: "parts".into(),
            archive_merge_parts_per_group: 3,
            archive_merge_max_duration_sec: 7200,
            archive_merge_max_size_mb: 2048,
            archive_merge_gap_sec: 5,
            archive_merge_delete_parts: true,
            archive_merge_copy: true,
            archive_merge_missing_guard: "warn".into(),
            archive_merge_missing_max_ratio: 0.05,
            archive_merge_timeline: "preserved".into(),
        }
    }
}

/// 转推配置（`16-L7接入层` §12.2）。
///
/// **默认关**：转推要额外常驻一个 ffmpeg 进程，没人订阅时它仍在拉分片、
/// 转封装，是纯浪费；打开与否应当是用户的显式选择。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    /// 是否启用转推端点。
    pub enabled: bool,
    /// 监听地址；空 = `127.0.0.1:0`（随机端口，懒启动）。
    ///
    /// 转推端点是**无鉴权**的裸 FLV 流（播放器 `<video>` 与 ffplay 都不能带
    /// 自定义头），所以只允许回环或内网地址——绑到 `0.0.0.0` 等于把主播画面
    /// 公开。校验在 `validate::validate_relay` 里做。
    pub bind: String,
    /// 转发访问令牌（可选）。非空时 `/stream/{room}` 与 `/api/relay/*` 需带
    /// `?token=` 或请求头；系统登录鉴权启用时也允许它只读访问
    /// `/api/relay/rooms` 与 `/api/cover`（Rex 插件用）。
    pub token: String,
    /// 对外访问根地址（可选，如 `https://vigil.example.com`）。
    ///
    /// 反代终止 HTTPS 后，Rex 导入链接与内嵌服务地址需要外部域名；配了它
    /// 则永远以它为准（忽略请求头），空 = 按请求头自动推断。
    pub public_url: String,
}

impl RelayConfig {
    /// 生效的监听地址。
    pub fn effective_bind(&self) -> String {
        let t = self.bind.trim();
        if t.is_empty() {
            "127.0.0.1:0".to_string()
        } else {
            t.to_string()
        }
    }
}

/// 冷热分层（`12-L3.5磁盘生命周期` §9.4）。
///
/// 三个字段全是「0 / 空 = 不启用」语义而不是报错：不配冷区是最常见的状态，
/// 让它启动失败毫无意义。真正配了却写错路径的情况由 `validate` 兜。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TieringConfig {
    /// 冷区根目录；空 = 不启用冷热分层。
    pub cold_root: String,
    /// 成品在热区保留天数，超过迁冷区；0 = 不迁。
    pub hot_days: i64,
    /// 冷区剩余低于此值（GB）则本轮不迁；0 = 不检查。
    ///
    /// 迁到一半没空间会留下「文件在冷区、DB 还指热区」的中间态，
    /// 比整批不迁更糟——所以要留出整批的余量而不是逐条检查。
    pub min_free_gb: i64,
}

impl TieringConfig {
    /// 是否启用（三个字段必须同时成立）。
    pub fn is_enabled(&self) -> bool {
        !self.cold_root.trim().is_empty() && self.hot_days > 0
    }

    /// 冷区根目录（`trim` 后）。
    pub fn cold_root(&self) -> &str {
        self.cold_root.trim()
    }

    /// 热区保留毫秒数。
    pub fn hot_span_ms(&self) -> i64 {
        self.hot_days.max(0).saturating_mul(24 * 60 * 60 * 1000)
    }

    /// 冷区最低剩余字节数。
    pub fn min_free_bytes(&self) -> u64 {
        crate::units::gb_to_bytes(u64::try_from(self.min_free_gb.max(0)).unwrap_or(0))
    }
}

/// 录制核参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecorderConfig {
    /// 轮询间隔（秒），实际会加随机抖动。
    pub interval: i64,
    /// 并发录制路数上限。
    pub max_concurrent: i64,
    /// 串行启动闸门（秒），0 表示不放行等待。
    pub start_gate_seconds: i64,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    /// 单文件最长时长（秒），0 表示不分割。
    pub max_duration: i64,
    /// progress 多久不推进判定卡死并重启（秒）。
    pub stall_timeout: i64,
    /// 一段录制至少多大才算有效（MB），低于视为空段删除。
    pub min_file_size_mb: i64,
    /// CDN 故障加速重连倍数（stall_timeout/该值），默认 3；0/1 不加速。
    pub stall_err_divisor: i64,
    /// 一段录制视为有效的最短时长（秒），低于标 too_short；0 不判定。
    pub min_valid_duration: f64,
    /// 原生 HLS 下载器分片并发数（1=串行）。
    pub segment_concurrency: i64,
    /// 开播初期档位等待窗口（秒），0 = 关闭等待。
    ///
    /// 对齐 fc2-live-dl `wait_for_quality_timeout`：只作用于首次选档，
    /// 窗口内清单出现目标档位就选它，超时按最近档位降级（见 `docs/02` §1.3）。
    pub quality_wait_secs: i64,
    /// 等待窗口内重拉 master 的间隔（秒），0 走默认 1。
    pub quality_wait_poll_secs: i64,
    /// 单分片文件体积上限（MB），0 不限。
    pub max_size_mb: i64,
    /// 连续「零字节」重试上限，`0` 表示不设用户上限（仍保留内置 30 次兜底）。
    pub max_retries: i64,
    /// 文件名模板。可用变量：`{platform}`（别名 `{site}`）`{host}` `{date}`
    /// `{time}` `{datetime}`（见 `crates/state/src/layout.rs::render_template`）。
    /// 未知变量原样保留，方便模板写错时一眼看出来。
    pub file_template: String,
    /// staging 文件命名模板（录制中原始文件，不含扩展名）。可用变量：
    /// `{platform}`（别名 `{site}`）`{host}` `{date}` `{time}` `{datetime}` `{seq}`。
    /// 切分后缀 `-P<nn>` 由程序自动追加，模板无需也不应包含。空串回落默认值。
    pub staging_template: String,
    /// 仅录音频。
    pub audio_only: bool,
    /// FLV 直链可调参数。
    pub flv: FlvConfig,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            interval: 20,
            max_concurrent: 4,
            start_gate_seconds: 3,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            max_duration: 1800,
            stall_timeout: 45,
            min_file_size_mb: 1,
            stall_err_divisor: 3,
            min_valid_duration: 0.0,
            segment_concurrency: 4,
            quality_wait_secs: 15,
            quality_wait_poll_secs: 1,
            max_size_mb: 500,
            max_retries: 0,
            file_template: "{platform}/{host}/{date}/{host}_{date}_{time}.mp4".into(),
            staging_template: "{platform}/{host}/{date}/{host}_{date}_{time}".into(),
            audio_only: false,
            flv: FlvConfig::default(),
        }
    }
}

/// FLV 直链（ffmpeg 拉流）协议参数；所有 0/空 表示沿用内置自动值。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FlvConfig {
    pub rw_timeout_sec: i64,
    pub analyze_sec: i64,
    pub probe_size_mb: i64,
    pub buf_size_kb: i64,
    pub max_muxing_queue: i64,
    pub reconnect_delay_max: i64,
    pub no_realtime: bool,
}

/// 出站网络（见 04§12.3、22§2.2）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetConfig {
    /// wreq 指纹档：chrome / safari / firefox。
    pub browser_profile: String,
    /// ECH 借用启用名单（语义见 docs/02 §1.2.1）：`[]` = 关闭 ECH，
    /// `"*"` = 任意主机，其余为精确主机或后缀（`stripchat.com` 覆盖
    /// `*.stripchat.com`）。
    pub ech_hosts: Vec<String>,
    /// 代理分腿（api/cdn/browse），空=直连。
    pub proxies: ProxiesConfig,
    /// 分腿独立认证（URL 未内嵌 `user:pass@` 时使用）。
    pub proxy_auth: ProxyAuthConfig,
    /// 代理全灭后的兜底：`direct`（默认）或 `fail`。
    pub proxy_fallback: String,
    /// 备份代理（按序尝试，主代理连不上时使用；不区分腿）。
    pub proxy_backups: Vec<String>,
    /// 是否启用**后台周期代理探测**（默认 true，每 600s 探每腿一次，仅写日志
    /// WARN、不进面板告警）。置 false 可彻底关掉这条定时探测噪声；手工探活
    /// （UI 里点探测）与业务真实失败告警不受此开关影响。
    pub periodic_probe: bool,
    /// 限流。
    pub limits: LimitsConfig,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            browser_profile: "chrome".into(),
            // 出厂关闭（对齐 refs `ech_enabled: false`）：空名单 = 不建任何 ECH
            // 客户端，API 腿直连。要启用就显式填名单（见 docs/02 §1.2.1）。
            ech_hosts: Vec::new(),
            proxies: ProxiesConfig::default(),
            proxy_auth: ProxyAuthConfig::default(),
            proxy_fallback: "direct".into(),
            proxy_backups: Vec::new(),
            periodic_probe: true,
            limits: LimitsConfig::default(),
        }
    }
}

/// 代理分腿（三条出站通道）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxiesConfig {
    pub api: String,
    pub cdn: String,
    pub browse: String,
    /// 封面抓取 / 成品上传腿（Bot API、webhook 附件）。
    pub upload: String,
    /// 期望出口地区（ISO 3166-1 alpha-2，如 `US`）；空 = 不校验。
    /// 用于 `cdn-cgi/trace` 的 `loc=` 比对，漂移记 `proxy_exit_mismatch`（22§4.2）。
    pub expected_exit_loc: String,
}

/// 分腿独立认证（22§2.1）。
///
/// 与 URL 内嵌 `socks5://user:pass@host:port` 并存：内嵌写法在多数代理
/// 服务商文档里是默认，但密码含 `@` / `:` / `/` 时必须走独立字段（URL 里
/// 这些字符要做百分号编码，手填极易出错）。两者都给时以独立字段为准。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyAuthConfig {
    pub api: ProxyCredential,
    pub cdn: ProxyCredential,
    pub browse: ProxyCredential,
    pub upload: ProxyCredential,
}

impl ProxyAuthConfig {
    /// 该腿的凭据（两项都非空才算配置了）。
    pub fn get(&self, leg: &str) -> Option<(&str, &str)> {
        let c = match leg {
            "api" => &self.api,
            "cdn" => &self.cdn,
            "browse" => &self.browse,
            "upload" => &self.upload,
            _ => return None,
        };
        c.as_pair()
    }

    /// 是否全部为空。
    pub fn is_empty(&self) -> bool {
        self.api.is_empty()
            && self.cdn.is_empty()
            && self.browse.is_empty()
            && self.upload.is_empty()
    }
}

/// 一条腿的代理凭据。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyCredential {
    pub username: String,
    pub password: String,
}

impl ProxyCredential {
    /// 成对且都非空。
    pub fn as_pair(&self) -> Option<(&str, &str)> {
        let u = self.username.trim();
        if u.is_empty() || self.password.is_empty() {
            return None;
        }
        Some((u, self.password.as_str()))
    }

    /// 两项都为空。
    pub fn is_empty(&self) -> bool {
        self.username.trim().is_empty() && self.password.is_empty()
    }
}

/// 限流参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    /// 每 host 每秒请求上限。
    pub per_host_rps: i64,
    /// 平台分组 RPS（同一平台多 host 合计）；`0` = 不设平台级闸（08§5.3）。
    pub per_platform_rps: i64,
    /// 全局并发上限。
    pub global_concurrency: i64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            per_host_rps: 8,
            per_platform_rps: 0,
            global_concurrency: 64,
        }
    }
}

/// HLS 取流协议专属参数（见 04§12.3、10-L3）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecordConfig {
    /// HLS 轮询间隔（ms），比探测更细。
    pub poll_interval_ms: i64,
    /// 连续空轮 → 下播。
    pub empty_round_limit: i64,
    /// 连续失败 → 重建 Session。
    pub pending_limit: i64,
    /// 单分片永久跳过阈值。
    pub segment_fail_limit: i64,
    /// 单分片下载超时（秒）；防止某分片卡死拖住整轮 HLS 拉取。<=0 归一为 30。
    pub segment_timeout_sec: i64,
    /// 源→写线程有界通道容量。
    pub write_queue: i64,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 1200,
            empty_round_limit: 10,
            pending_limit: 20,
            segment_fail_limit: 5,
            segment_timeout_sec: 300,
            write_queue: 256,
        }
    }
}

/// 后处理。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PostConfig {
    pub gen_srt: bool,
    pub script: String,
    pub workers: i64,
    pub queue_size: i64,
    /// 负载自适应并发（AIMD）。开启后后处理按整机 CPU/内存压力动态收缩/扩张并发，
    /// 给录制让路（对齐参考 `girlscam` post `adaptive_concurrency`）。
    pub adaptive_concurrency: bool,
    /// CPU 高压阈值（%）：平滑 CPU ≥ 此值进入 High 档，乘性退避。
    pub cpu_high_pct: f64,
    /// 恢复加并发的 CPU 下限阈值（%）：平滑 CPU ≤ 此值才回 Comfortable 加性增。
    /// 需小于 `cpu_high_pct`（两者构成迟滞带）。
    pub cpu_low_pct: f64,
}

impl Default for PostConfig {
    fn default() -> Self {
        Self {
            gen_srt: false,
            script: String::new(),
            workers: 2,
            queue_size: 64,
            adaptive_concurrency: true,
            cpu_high_pct: 80.0,
            cpu_low_pct: 55.0,
        }
    }
}

/// 后处理流水线。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineConfig {
    pub stages: Vec<PipelineStage>,
}

/// 单个流水线阶段。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineStage {
    pub name: String,
    /// 用 Option 区分「没写」和「写了 false」。
    pub enabled: Option<bool>,
    pub options: Option<BTreeMap<String, serde_yaml::Value>>,
}

/// 监控 / 自动重启 / 事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MonitorConfig {
    pub disk_min_free_gb: i64,
    pub disk_check_interval: i64,
    pub heartbeat_timeout: i64,
    pub event_history: i64,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            disk_min_free_gb: 2,
            disk_check_interval: 60,
            heartbeat_timeout: 10,
            event_history: 500,
        }
    }
}

/// 告警。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertConfig {
    pub webhook: String,
    pub channels: Vec<AlertChannel>,
    pub min_interval: i64,
    pub notify_on: Vec<String>,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            webhook: String::new(),
            channels: Vec::new(),
            min_interval: 300,
            notify_on: Vec::new(),
        }
    }
}

/// 告警渠道。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertChannel {
    pub kind: String,
    pub url: String,
    pub extra: String,
}

/// Telegram MTProto 直传（`18§6.3` / N-7）。
///
/// 独立成段而不是塞进 `alert.channels[*]`：`AlertChannel` 只有
/// `kind/url/extra` 三个字段，与旧 `config.yml` 1:1，加字段会让「配置对不上」
/// 这条排查线索失效。MTProto 是纯增量能力（>2 GiB 才用到），单开一段。
///
/// 四项全默认时整段不生效——`api_id = 0` 是「未注册」，此时 >2 GiB 的成品
/// 会被明确拒（`notify.no_credentials`），不会静默退化成 Bot API 白传 2 GiB。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MtProtoConfig {
    /// 应用 id（`my.telegram.org` 申请）。0 = 未注册。
    pub api_id: i32,
    /// 应用 hash。只在未来的用户登录路径用到，当前仅做存在性校验。
    pub api_hash: String,
    /// 目标 DC 编号（1..=5）。
    ///
    /// 必须与 `data/telegram.session` 里记录的 DC 一致——`auth_key` 是**按 DC
    /// 独立**的，拿 DC2 的 key 连 DC4 会直接被判 `auth_key_id` 不匹配。
    pub dc_id: u8,
    /// 目标 peer，形如 `channel:1234567890#-1001234567890123`。
    ///
    /// `#` 后面是 `access_hash`。空 = 走 Bot API，不做 MTProto 直传。
    pub peer: String,
    /// 服务端 RSA 公钥表路径；空 = `data/telegram-keys.json`。
    pub keys_file: String,
    /// 会话文件路径；空 = `data/telegram.session`。
    pub session_file: String,
}

impl MtProtoConfig {
    /// 是否具备直传条件（`api_id` 与 `peer` 都给了）。
    pub fn is_enabled(&self) -> bool {
        self.api_id > 0 && !self.peer.trim().is_empty()
    }

    /// 目标 DC，钳到 1..=5。
    pub fn dc_id(&self) -> u8 {
        self.dc_id.clamp(1, 5)
    }

    /// 公钥表路径。
    pub fn keys_path(&self, data_dir: &std::path::Path) -> std::path::PathBuf {
        let raw = self.keys_file.trim();
        if raw.is_empty() {
            data_dir.join("telegram-keys.json")
        } else {
            std::path::PathBuf::from(raw)
        }
    }

    /// 会话文件路径。
    pub fn session_path(&self, data_dir: &std::path::Path) -> std::path::PathBuf {
        let raw = self.session_file.trim();
        if raw.is_empty() {
            data_dir.join(crate::mtproto_session_name())
        } else {
            std::path::PathBuf::from(raw)
        }
    }
}

/// 会话文件默认名（与 `vigilrec-notify` 的 `SESSION_FILE_NAME` 同值）。
///
/// 复制一份常量而不是反向依赖 `vigilrec-notify`：`config` 是最底层 crate，
/// 让它依赖 `notify` 会形成 `notify -> config -> notify` 的环。
pub fn mtproto_session_name() -> &'static str {
    "telegram.session"
}

/// 可观测性（`21-可观测性与Grafana` §6）。
///
/// 默认 **关闭** Prometheus 导出：`/metrics` 会把全部房间 id 与平台 id 作为
/// label 暴露出去，单机自用没必要；内建 `/api/system`、`/api/stats`、SSE 三条
/// 通路**永远可用**（`21§1` 的 A 面），不依赖本段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObserveConfig {
    /// 是否开启 `GET /metrics`。
    pub prometheus: bool,
    /// 指标路径（允许改，便于同端口挂多个 exporter 时区分）。
    pub metrics_path: String,
    /// `room` 标签取房间 id 的前 N 个字符（控基数，`21§2.3`）。
    pub room_label_len: usize,
}

impl Default for ObserveConfig {
    fn default() -> Self {
        Self {
            prometheus: false,
            metrics_path: "/metrics".into(),
            room_label_len: 8,
        }
    }
}

/// 自更新配置（`17§13.3`、`16§12.6`）。
///
/// # 为什么默认全关
///
/// 自更新是这个程序里唯一会**改写自身二进制**的动作。默认开启意味着任何能
/// 访问 `/api` 的人都能让进程换掉自己——而单机部署通常没开鉴权。所以
/// `allow_self_replace` 默认 `false`：`GET` 检查更新随时可用（只读），
/// `POST` 触发替换必须显式打开。
///
/// `manifest_url` 为空时不做任何网络请求：离线部署（内网、无出口）是常态，
/// 每次启动去拉一个拉不到的清单只会让日志充满超时。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    /// ffmpeg 三件套与 `ffmpeg-build.json` 所在目录（相对工作目录）。
    pub tools_dir: String,
    /// GitHub release 镜像前缀（如 `https://ghproxy.example.com/`），空=直连。
    pub ffmpeg_mirror: String,
    /// 二进制更新清单 URL，空=不检查更新。
    pub manifest_url: String,
    /// 是否允许 `POST /api/system/self_update` 替换自身二进制。
    pub allow_self_replace: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            tools_dir: "tools".into(),
            ffmpeg_mirror: String::new(),
            manifest_url: String::new(),
            allow_self_replace: false,
        }
    }
}

/// 平台插件源与自动更新（docs/02、docs/06）。
///
/// `index_url` 可以指向 GitHub 仓库的 `platforms/index.json`，也可以指向
/// `platforms` 目录（自动补 `/index.json`）；为空 = 只用内置 1.0.0 清单与本地
/// `data/platforms/`，不做任何网络请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginsConfig {
    /// 平台插件索引地址（如 `https://raw.githubusercontent.com/<owner>/<repo>/main/platforms`）。
    pub index_url: String,
    /// 启动与周期检查是否有新版本；false 时只能通过平台管理手动检查更新。
    pub auto_update: bool,
    /// 自动检查间隔（小时）；0 表示只在启动时检查一次。
    pub check_interval_hours: u64,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            index_url: String::new(),
            auto_update: true,
            check_interval_hours: 24,
        }
    }
}

/// Agora 原生 WebRTC 录制参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgoraConfig {
    pub app_id: String,
    pub token: String,
    /// 字符串形式，默认 "0"。
    pub uid: String,
    pub max_size_mb: i64,
    pub audio_mode: String,
    pub frame_rate_mode: String,
    /// 云代理可用性探测开关（docs/02 §1.2 表 16）。
    pub cloud_proxy: bool,
}

impl Default for AgoraConfig {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            token: String::new(),
            uid: "0".into(),
            max_size_mb: 0,
            audio_mode: String::new(),
            frame_rate_mode: String::new(),
            cloud_proxy: false,
        }
    }
}

/// Kiwi 网关内置默认地址（鲍鱼与多彩共用）。
pub const KIWI_HOST_DEFAULT: &str = "123.207.49.60";
pub const KIWI_PORT_DEFAULT: u16 = 9648;
pub const KIWI_LEGACY_HOST_DEFAULT: &str = "162.14.199.148";
pub const KIWI_LEGACY_PORT_DEFAULT: u16 = 9875;
pub const KIWI_BOOTSTRAP_HOST_DEFAULT: &str = "75a89a88ffdd4b5eab6d58994a3854a0.aliyunl.com";
pub const KIWI_BOOTSTRAP_PORT_DEFAULT: u16 = 8003;

/// Kiwi 网关参数（鲍鱼与多彩共用）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KiwiConfig {
    /// 9648 主网关地址（kiwi_go 业务/签发入口，支持节点池时仍动态选路）。
    pub host: String,
    pub port: u16,
    /// 9875 旧网关地址（登录/签发兜底）。
    pub legacy_host: String,
    pub legacy_port: u16,
    /// 8003 节点池引导地址。
    pub bootstrap_host: String,
    pub bootstrap_port: u16,
}

impl Default for KiwiConfig {
    fn default() -> Self {
        Self {
            host: KIWI_HOST_DEFAULT.into(),
            port: KIWI_PORT_DEFAULT,
            legacy_host: KIWI_LEGACY_HOST_DEFAULT.into(),
            legacy_port: KIWI_LEGACY_PORT_DEFAULT,
            bootstrap_host: KIWI_BOOTSTRAP_HOST_DEFAULT.into(),
            bootstrap_port: KIWI_BOOTSTRAP_PORT_DEFAULT,
        }
    }
}

/// MOUFLON 密钥同步。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MouflonConfig {
    pub worker_url: String,
    pub auth_token: String,
    pub sync_interval: i64,
}

/// 平台凭据与开关。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformConfig {
    pub enabled: bool,
    pub use_proxy: bool,
    pub username: String,
    pub password: String,
    pub cookie: String,
    pub language: String,
    pub preferred_codec: String,
    /// 聚合平台（鲍鱼）子平台级代理覆盖：子平台 id → 是否走代理。
    ///
    /// 缺省（没写）时继承 `use_proxy`；Hot51(473) 例外，它在适配器里内置为
    /// 「走代理」——RTMP 源站有地区白名单，直连在生产环境必然失败。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sub_proxies: BTreeMap<String, bool>,
    pub extra: BTreeMap<String, String>,
}

impl PlatformConfig {
    /// 显式选择的登录身份（存于 `extra`，值 `"member"` / `"guest"`；缺省按默认）。
    ///
    /// 持久化在 `config.yml`，重启后保留；取代早先只放进程内存的身份选择。
    pub const ACTIVE_IDENTITY_KEY: &'static str = "active_identity";

    /// 读取显式选择的登录身份（空串视为未选择）。
    pub fn active_identity(&self) -> Option<&str> {
        self.extra
            .get(Self::ACTIVE_IDENTITY_KEY)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }
}

/// 单个房间。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoomConfig {
    pub platform: String,
    pub url: String,
    pub name: String,
    /// 用 Option 区分「没写」与「写了 false」；没写默认启用。
    pub enabled: Option<bool>,
    /// 重要房间：探测间隔减半。
    pub important: bool,
    /// 域 Profile 名（见 07-L1.5）；空 = 内置 `default`（FSW 全兜底）。
    pub profile: Option<String>,
}

impl RoomConfig {
    /// 未显式配置时默认启用。
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 出厂默认**关闭** ECH：对齐 refs `StripchatRecorder.ech_enabled = false`。
    /// 名单非空就等于默认开 ECH，会让 API 腿一上手就钉 CF 边缘（被拦时的
    /// 排查成本远高于用户显式开启的成本）。
    #[test]
    fn net_default_disables_ech() {
        assert!(NetConfig::default().ech_hosts.is_empty());
    }

    #[test]
    fn kiwi_defaults_are_builtin_shared_gateways() {
        let k = KiwiConfig::default();
        assert_eq!(k.host, KIWI_HOST_DEFAULT);
        assert_eq!(k.port, KIWI_PORT_DEFAULT);
        assert_eq!(k.legacy_host, KIWI_LEGACY_HOST_DEFAULT);
        assert_eq!(k.legacy_port, KIWI_LEGACY_PORT_DEFAULT);
        assert_eq!(k.bootstrap_host, KIWI_BOOTSTRAP_HOST_DEFAULT);
        assert_eq!(k.bootstrap_port, KIWI_BOOTSTRAP_PORT_DEFAULT);
        let yaml = serde_yaml::to_string(&Config::default()).expect("serialize");
        assert!(yaml.contains("kiwi:"), "Config 序列化应包含 kiwi 段");
    }

    /// 平台登录身份显式选择（`extra.active_identity`）必须随 config.yml 往返保留。
    #[test]
    fn platform_active_identity_persists_via_extra() {
        let mut p = PlatformConfig::default();
        assert_eq!(p.active_identity(), None);
        p.extra.insert(
            PlatformConfig::ACTIVE_IDENTITY_KEY.to_string(),
            "guest".to_string(),
        );
        let text = serde_yaml::to_string(&p).expect("serialize");
        let back: PlatformConfig = serde_yaml::from_str(&text).expect("deserialize");
        assert_eq!(back.active_identity(), Some("guest"));
        p.extra.insert(
            PlatformConfig::ACTIVE_IDENTITY_KEY.to_string(),
            "  ".to_string(),
        );
        assert_eq!(p.active_identity(), None, "空白视为未选择");
    }
}
