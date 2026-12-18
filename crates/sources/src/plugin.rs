//! 平台插件（2026-12-18）：manifest + 可选 WASM 适配器 + GitHub 自动更新。
//!
//! # 形态
//!
//! 仓库根 `platforms/<id>/manifest.yml` 是每个平台的插件清单（版本 `1.0.0` 起）；
//! `platforms/index.json` 是索引（带每个文件的 sha256）。项目启动时：
//!
//! 1. 读**内置清单**（编译进二进制的 14 份 `platforms/*/manifest.yml`，离线兜底）；
//! 2. 覆盖 `data/platforms/<id>/` 下校验通过的本地已安装版本；
//! 3. 按 manifest 的 `adapter` 字段装配适配器：
//!    - `builtin`：继续用现有 Rust 内置适配器（当前 14 个平台都是 1.0.0 builtin）；
//!    - `declarative`：`stream_template + hosts` 声明式适配器（同旧侧载）；
//!    - `wasm`：`adapter.wasm`，沙箱执行 `probe`/`resolve`，宿主提供 HTTP/日志。
//!
//! # 信任边界
//!
//! 更新源只接受 http/https 且按 index 里的 sha256 校验每个下载文件；校验失败/网络
//! 失败一律保留本地旧版或内置 1.0.0，不删除、不阻塞录制。WASM 在 wasmi 解释器中
//! 运行，只能通过宿主显式导入的 `env.http` / `env.log` 交互，不能直接访问文件与
//! 凭据目录（凭据由宿主放进请求 JSON，仅当该插件被选来探测时才提供）。
//!
//! 完整规范与 WASM ABI 见 `docs/06-框架基座与平台扩展规范.md` §9。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::registry::AdapterRegistry;
use crate::sidecar::{DeclarativeAdapter, Manifest as SidecarManifest, StreamKind};
use crate::types::{
    Container, DirectPlan, FlvPlan, HlsKeys, HlsPlan, LiveStatus, Probe, ProbeData, ProbeFlags,
    ProxyLeg, RoomRef, RtmpPlan, StreamPlan, VariantPolicy,
};
use vigilrec_net::HttpClient;

/// 内置平台清单（编译期嵌入）。
pub const BUNDLED_MANIFESTS: &[(&str, &str)] = &[
    (
        "douyin",
        include_str!("../../../platforms/douyin/manifest.yml"),
    ),
    (
        "baoyu",
        include_str!("../../../platforms/baoyu/manifest.yml"),
    ),
    (
        "duocai",
        include_str!("../../../platforms/duocai/manifest.yml"),
    ),
    (
        "stripchat",
        include_str!("../../../platforms/stripchat/manifest.yml"),
    ),
    (
        "chaturbate",
        include_str!("../../../platforms/chaturbate/manifest.yml"),
    ),
    ("cam4", include_str!("../../../platforms/cam4/manifest.yml")),
    (
        "camsoda",
        include_str!("../../../platforms/camsoda/manifest.yml"),
    ),
    (
        "amateurtv",
        include_str!("../../../platforms/amateurtv/manifest.yml"),
    ),
    (
        "pandatv",
        include_str!("../../../platforms/pandatv/manifest.yml"),
    ),
    ("soop", include_str!("../../../platforms/soop/manifest.yml")),
    ("bigo", include_str!("../../../platforms/bigo/manifest.yml")),
    ("fc2", include_str!("../../../platforms/fc2/manifest.yml")),
    (
        "agora",
        include_str!("../../../platforms/agora/manifest.yml"),
    ),
    (
        "generic",
        include_str!("../../../platforms/generic/manifest.yml"),
    ),
];

/// manifest 格式版本。
pub const PLUGIN_SCHEMA: u32 = 1;
/// 索引格式版本。
pub const INDEX_SCHEMA: u32 = 1;
/// 单份 manifest 字节上限。
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// 单个 WASM 字节上限。
pub const MAX_WASM_BYTES: usize = 8 * 1024 * 1024;
/// 索引文件字节上限。
pub const MAX_INDEX_BYTES: usize = 1024 * 1024;
/// 索引/资源请求超时。
const FETCH_TIMEOUT_SECS: u64 = 30;

/// 平台插件类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    #[default]
    Platform,
    Transport,
}

impl PluginKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Transport => "transport",
        }
    }
}

/// 适配器实现形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginAdapterKind {
    /// 内置 Rust 适配器（当前 14 个平台的 1.0.0）。
    #[default]
    Builtin,
    /// 声明式模板（hosts + stream_template）。
    Declarative,
    /// WASM 沙箱插件（probe/resolve 导出）。
    Wasm,
}

impl PluginAdapterKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Declarative => "declarative",
            Self::Wasm => "wasm",
        }
    }
}

/// 一份平台插件 manifest（`platforms/<id>/manifest.yml`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    #[serde(default = "default_plugin_schema")]
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub kind: PluginKind,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub adapter: PluginAdapterKind,
    /// 声明式平台：流地址模板（必须 https、恰含一个 `{room}`）。
    #[serde(default)]
    pub stream_template: String,
    /// 声明式平台：流容器类型（缺省 hls）。
    #[serde(default)]
    pub stream_kind: StreamKind,
    /// WASM 平台：同目录下的 `.wasm` 文件名。
    #[serde(default)]
    pub wasm: Option<String>,
    /// 平台声明的取流协议（`hls`/`flv`/`rtmp`/`webrtc` 等，供新插件合成能力条目）。
    #[serde(default)]
    pub protocols: Vec<String>,
}

fn default_plugin_schema() -> u32 {
    PLUGIN_SCHEMA
}

impl PluginManifest {
    /// 校验 manifest 的字段与当前 schema。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != PLUGIN_SCHEMA {
            return Err(format!(
                "schema {} 与支持的 {PLUGIN_SCHEMA} 不符",
                self.schema
            ));
        }
        validate_id(&self.id)?;
        if self.name.trim().is_empty() {
            return Err("name 不得为空".into());
        }
        parse_version(&self.version)?;
        for host in &self.hosts {
            let h = host.trim();
            if h.is_empty()
                || h.contains('/')
                || h.contains(':')
                || h.contains(char::is_whitespace)
                || !h.is_ascii()
            {
                return Err(format!("host `{host}` 不是裸主机名"));
            }
        }
        match self.adapter {
            PluginAdapterKind::Builtin => {}
            PluginAdapterKind::Declarative => {
                if self.hosts.is_empty() {
                    return Err("声明式插件必须提供 hosts".into());
                }
                let spec = SidecarManifest {
                    id: self.id.clone(),
                    hosts: self.hosts.clone(),
                    stream_template: self.stream_template.clone(),
                    kind: self.stream_kind,
                };
                spec.validate()?;
            }
            PluginAdapterKind::Wasm => {
                let w = self
                    .wasm
                    .as_deref()
                    .ok_or_else(|| "wasm 插件缺少 wasm 文件名".to_string())?;
                if w.is_empty()
                    || w.contains('/')
                    || w.contains('\\')
                    || w.contains("..")
                    || !w.ends_with(".wasm")
                {
                    return Err(format!("wasm 文件名非法：`{w}`"));
                }
            }
        }
        Ok(())
    }
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 32 {
        return Err("id 长度必须在 1..=32".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err("id 只能是小写字母/数字/下划线/连字符".into());
    }
    Ok(())
}

/// 简单 semver（x.y.z）比较：平台插件版本不用预发布后缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl FromStr for SemVer {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().split('.');
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("版本号 `{s}` 不是 x.y.z"));
        };
        let parse = |v: &str, name: &str| -> Result<u64, String> {
            v.parse::<u64>()
                .map_err(|_| format!("版本号 `{s}` 的 {name} 非法"))
        };
        Ok(Self {
            major: parse(a, "major")?,
            minor: parse(b, "minor")?,
            patch: parse(c, "patch")?,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
    }
}

pub fn parse_version(s: &str) -> Result<SemVer, String> {
    s.parse()
}

/// 索引条目（`platforms/index.json` 的 `plugins[]`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginIndexEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub adapter: String,
    pub manifest_url: String,
    pub manifest_sha256: String,
    #[serde(default)]
    pub wasm_url: Option<String>,
    #[serde(default)]
    pub wasm_sha256: Option<String>,
    #[serde(default)]
    pub wasm_size: Option<u64>,
}

/// 索引文件（`platforms/index.json`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginIndex {
    pub schema: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<PluginIndexEntry>,
}

/// 本地生效的插件条目。
#[derive(Debug, Clone, Serialize)]
pub struct PluginEntry {
    #[serde(flatten)]
    pub manifest: PluginManifest,
    /// `bundled`（内置 1.0.0）或 `local`（data/platforms 下已安装版本）。
    pub source: &'static str,
    /// 本地插件目录（bundled 为 None），不序列化给前端。
    #[serde(skip)]
    pub dir: Option<PathBuf>,
}

impl PluginEntry {
    #[must_use]
    pub fn version(&self) -> Option<SemVer> {
        parse_version(&self.manifest.version).ok()
    }
}

/// 单条插件更新结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUpdate {
    pub id: String,
    pub from: String,
    pub to: String,
}

/// 单条插件更新失败。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUpdateFailure {
    pub id: String,
    pub error: String,
}

/// 一次检查更新的报告。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateReport {
    pub checked: usize,
    pub updated: Vec<PluginUpdate>,
    pub skipped: usize,
    pub failed: Vec<PluginUpdateFailure>,
    pub checked_at_ms: i64,
}

/// 旧侧载清单转成声明式插件 manifest 的桥。
fn bundled_entries() -> BTreeMap<String, PluginEntry> {
    let mut map = BTreeMap::new();
    for (id, text) in BUNDLED_MANIFESTS {
        match serde_yaml::from_str::<PluginManifest>(text) {
            Ok(m) => match m.validate() {
                Ok(()) => {
                    map.insert(
                        m.id.clone(),
                        PluginEntry {
                            manifest: m,
                            source: "bundled",
                            dir: None,
                        },
                    );
                }
                Err(e) => tracing::warn!(id, error = %e, "内置平台清单校验失败，跳过"),
            },
            Err(e) => tracing::warn!(id, error = %e, "内置平台清单解析失败，跳过"),
        }
    }
    map
}

/// 从本地目录扫描插件；无效条目只 warn 并保留内置兜底。
fn scan_entries(local_dir: &Path) -> BTreeMap<String, PluginEntry> {
    let mut map = bundled_entries();
    let read = match std::fs::read_dir(local_dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return map,
        Err(e) => {
            tracing::warn!(dir = %local_dir.display(), error = %e, "平台插件目录不可读，使用内置清单");
            return map;
        }
    };
    let mut dirs: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let manifest_path = dir.join("manifest.yml");
        let meta = match std::fs::metadata(&manifest_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > MAX_MANIFEST_BYTES as u64 {
            tracing::warn!(path = %manifest_path.display(), "平台插件清单过大，跳过");
            continue;
        }
        let text = match std::fs::read_to_string(&manifest_path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(path = %manifest_path.display(), error = %e, "平台插件清单读取失败，跳过");
                continue;
            }
        };
        let manifest = match serde_yaml::from_str::<PluginManifest>(&text) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(path = %manifest_path.display(), error = %e, "平台插件清单解析失败，跳过");
                continue;
            }
        };
        if let Err(e) = manifest.validate() {
            tracing::warn!(path = %manifest_path.display(), id = %manifest.id, error = %e, "平台插件清单校验失败，跳过");
            continue;
        }
        if manifest.adapter == PluginAdapterKind::Wasm {
            let file = manifest.wasm.as_deref().unwrap_or("adapter.wasm");
            let wasm_path = dir.join(file);
            match std::fs::metadata(&wasm_path) {
                Ok(m) if m.len() <= MAX_WASM_BYTES as u64 => {}
                Ok(m) => {
                    tracing::warn!(path = %wasm_path.display(), bytes = m.len(), "平台插件 WASM 过大，跳过本地版本");
                    continue;
                }
                Err(_) => {
                    tracing::warn!(path = %wasm_path.display(), "平台插件 WASM 缺失，跳过本地版本");
                    continue;
                }
            }
        }
        if let Some(bundled) = map.get(&manifest.id) {
            let (Ok(new_v), Ok(old_v)) = (
                parse_version(&manifest.version),
                parse_version(&bundled.manifest.version),
            ) else {
                continue;
            };
            if new_v < old_v {
                tracing::warn!(
                    id = %manifest.id,
                    local = %manifest.version,
                    bundled = %bundled.manifest.version,
                    "本地平台插件版本低于内置，保留内置兜底"
                );
                continue;
            }
        }
        map.insert(
            manifest.id.clone(),
            PluginEntry {
                manifest,
                source: "local",
                dir: Some(dir),
            },
        );
    }
    map
}

/// 平台插件管理器：拥有共享注册表与最新快照；支持热重载与从索引更新。
pub struct PluginManager {
    local_dir: PathBuf,
    sidecar_dir: Option<PathBuf>,
    registry: Arc<AdapterRegistry>,
    state: RwLock<ManagerState>,
}

#[derive(Default)]
struct ManagerState {
    plugins: BTreeMap<String, PluginEntry>,
    last_check_ms: Option<i64>,
    last_error: Option<String>,
    last_report: Option<UpdateReport>,
}

impl PluginManager {
    /// 载入内置清单 + 本地 `data/platforms` + 旧侧载目录；同时替换注册表。
    pub fn load(local_dir: PathBuf, sidecar_dir: Option<PathBuf>) -> Arc<Self> {
        let registry = Arc::new(AdapterRegistry::builtin());
        let mgr = Arc::new(Self {
            local_dir,
            sidecar_dir,
            registry: registry.clone(),
            state: RwLock::new(ManagerState::default()),
        });
        if let Err(e) = mgr.reload() {
            tracing::warn!(error = %e, "平台插件初次加载失败，使用内置适配器");
        }
        mgr
    }

    /// 当前共享适配器注册表（Engine 与 HTTP 共用同一份句柄）。
    #[must_use]
    pub fn registry(&self) -> Arc<AdapterRegistry> {
        Arc::clone(&self.registry)
    }

    /// 重扫本地目录与内置清单并热替换适配器列表。
    pub fn reload(&self) -> Result<(), String> {
        let plugins = scan_entries(&self.local_dir);
        let adapters = build_adapter_list(&plugins, self.sidecar_dir.as_deref());
        self.registry.replace_all(adapters);
        {
            let mut st = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.plugins = plugins;
        }
        Ok(())
    }

    /// 当前插件快照（按 id 排序）。
    #[must_use]
    pub fn snapshot(&self) -> Vec<PluginEntry> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plugins
            .values()
            .cloned()
            .collect()
    }

    /// 按 id 查插件。
    #[must_use]
    pub fn find(&self, id: &str) -> Option<PluginEntry> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plugins
            .get(id)
            .cloned()
    }

    /// 最近一次检查信息：`(last_check_ms, last_error, last_report)`。
    #[must_use]
    pub fn last_check(&self) -> (Option<i64>, Option<String>, Option<UpdateReport>) {
        let st = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            st.last_check_ms,
            st.last_error.clone(),
            st.last_report.clone(),
        )
    }

    /// 从远端索引检查并安装更新。
    ///
    /// 任意单个插件下载/校验失败只记入 `failed`，保留已有本地/内置版本，不影响
    /// 其它插件；索引本身不可读/格式错误才返回 `Err`。
    pub async fn update_from_index(
        &self,
        index_url: &str,
        http: &Arc<dyn HttpClient>,
    ) -> Result<UpdateReport, String> {
        let checked_at = vigilrec_config::clock::wall_ms();
        let result = self.update_inner(index_url, http, checked_at).await;
        let mut st = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_check_ms = Some(checked_at);
        match &result {
            Ok(report) => {
                st.last_error = if report.failed.is_empty() {
                    None
                } else {
                    Some(format!("{} 个平台插件更新失败", report.failed.len()))
                };
                st.last_report = Some(report.clone());
            }
            Err(e) => st.last_error = Some(e.clone()),
        }
        drop(st);
        if result.is_ok() {
            let _ = self.reload();
        }
        result
    }

    async fn update_inner(
        &self,
        index_url: &str,
        http: &Arc<dyn HttpClient>,
        checked_at_ms: i64,
    ) -> Result<UpdateReport, String> {
        let raw = index_url.trim();
        vigilrec_config::security::validate_outbound_url(raw)
            .map_err(|e| format!("索引地址非法：{e}"))?;
        let (idx_url, base) = if raw.ends_with(".json") {
            let base = raw.rsplit_once('/').map_or("", |(b, _)| b).to_string();
            (raw.to_string(), base)
        } else {
            let base = raw.trim_end_matches('/').to_string();
            (format!("{base}/index.json"), base)
        };
        let body = fetch_bytes(http, &idx_url, MAX_INDEX_BYTES).await?;
        let index: PluginIndex =
            serde_json::from_slice(&body).map_err(|e| format!("插件索引不是合法 JSON：{e}"))?;
        if index.schema != INDEX_SCHEMA {
            return Err(format!(
                "插件索引 schema {} 与支持的 {INDEX_SCHEMA} 不符",
                index.schema
            ));
        }
        if index.plugins.is_empty() {
            return Err("插件索引为空（地址可能不是 platforms/index.json）".into());
        }
        let mut report = UpdateReport {
            checked: index.plugins.len(),
            checked_at_ms,
            ..Default::default()
        };
        for entry in &index.plugins {
            let id = entry.id.clone();
            match self.apply_entry(entry, &base, http).await {
                Ok(Some(upd)) => report.updated.push(upd),
                Ok(None) => report.skipped += 1,
                Err(e) => report.failed.push(PluginUpdateFailure { id, error: e }),
            }
        }
        Ok(report)
    }

    async fn apply_entry(
        &self,
        entry: &PluginIndexEntry,
        base: &str,
        http: &Arc<dyn HttpClient>,
    ) -> Result<Option<PluginUpdate>, String> {
        validate_id(&entry.id)?;
        let remote_v = parse_version(&entry.version)?;
        let current = self.find(&entry.id);
        let current_v = current
            .as_ref()
            .and_then(|p| p.version())
            .unwrap_or(SemVer {
                major: 0,
                minor: 0,
                patch: 0,
            });
        if remote_v <= current_v {
            return Ok(None);
        }
        if !is_sha256_hex(&entry.manifest_sha256) {
            return Err("manifest_sha256 不是 64 位十六进制".into());
        }
        let manifest_url = resolve_plugin_url(base, &entry.manifest_url)?;
        let manifest_bytes = fetch_bytes(http, &manifest_url, MAX_MANIFEST_BYTES).await?;
        let got = sha256_hex(&manifest_bytes);
        if !got.eq_ignore_ascii_case(&entry.manifest_sha256) {
            return Err(format!(
                "manifest sha256 不匹配（期望 {}，实际 {got}）",
                entry.manifest_sha256
            ));
        }
        let manifest: PluginManifest = serde_yaml::from_slice(&manifest_bytes)
            .map_err(|e| format!("远端 manifest 解析失败：{e}"))?;
        manifest.validate()?;
        if manifest.id != entry.id {
            return Err(format!(
                "manifest.id `{}` 与索引条目 `{}` 不一致",
                manifest.id, entry.id
            ));
        }
        if manifest.version != entry.version {
            return Err(format!(
                "manifest.version `{}` 与索引 `{}` 不一致",
                manifest.version, entry.version
            ));
        }
        if manifest.adapter.as_str() != entry.adapter {
            return Err(format!(
                "manifest.adapter `{}` 与索引 `{}` 不一致",
                manifest.adapter.as_str(),
                entry.adapter
            ));
        }
        let mut wasm_bytes: Option<Vec<u8>> = None;
        let mut wasm_sha: Option<String> = None;
        if manifest.adapter == PluginAdapterKind::Wasm {
            let wasm_url = entry
                .wasm_url
                .as_deref()
                .ok_or_else(|| "wasm 插件索引缺少 wasm_url".to_string())?;
            let want_sha = entry
                .wasm_sha256
                .as_deref()
                .filter(|s| is_sha256_hex(s))
                .ok_or_else(|| "wasm 插件索引缺少合法 wasm_sha256".to_string())?;
            let url = resolve_plugin_url(base, wasm_url)?;
            let bytes = fetch_bytes(http, &url, MAX_WASM_BYTES).await?;
            if let Some(size) = entry.wasm_size {
                if bytes.len() as u64 != size {
                    return Err(format!("wasm 字节数 {} 与索引 {size} 不符", bytes.len()));
                }
            }
            let got = sha256_hex(&bytes);
            if !got.eq_ignore_ascii_case(want_sha) {
                return Err(format!("wasm sha256 不匹配（期望 {want_sha}，实际 {got}）"));
            }
            wasm_bytes = Some(bytes);
            wasm_sha = Some(got);
        }

        let tmp = self
            .local_dir
            .join(format!(".tmp-{}-{}", entry.id, entry.version));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{e}"))?;
        let write = |name: &str, data: &[u8]| -> Result<(), String> {
            std::fs::write(tmp.join(name), data).map_err(|e| format!("写入 {name} 失败：{e}"))
        };
        write("manifest.yml", &manifest_bytes)?;
        if let (Some(bytes), Some(wasm_name)) = (wasm_bytes.as_deref(), manifest.wasm.as_deref()) {
            write(wasm_name, bytes)?;
        }
        let meta = serde_json::json!({
            "id": entry.id,
            "version": entry.version,
            "manifest_sha256": entry.manifest_sha256,
            "wasm_sha256": wasm_sha,
            "installed_at_ms": checked_at_ms_now(),
            "source": format!("{base}/{}", entry.manifest_url.trim_start_matches('/')),
        });
        write(
            ".installed.json",
            serde_json::to_vec_pretty(&meta)
                .map_err(|e| format!("序列化安装元数据失败：{e}"))?
                .as_slice(),
        )?;
        let target = self.local_dir.join(&entry.id);
        let backup = self.local_dir.join(format!(".old-{}", entry.id));
        if backup.exists() {
            let _ = std::fs::remove_dir_all(&backup);
        }
        if target.exists() {
            std::fs::rename(&target, &backup).map_err(|e| format!("备份旧插件失败：{e}"))?;
        }
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::rename(&backup, &target);
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("安装新插件失败：{e}"));
        }
        if backup.exists() {
            let _ = std::fs::remove_dir_all(&backup);
        }
        tracing::info!(
            id = %entry.id,
            from = %current_v,
            to = %entry.version,
            "平台插件已更新"
        );
        Ok(Some(PluginUpdate {
            id: entry.id.clone(),
            from: if current.is_some() {
                current_v.to_string()
            } else {
                "0.0.0".into()
            },
            to: entry.version.clone(),
        }))
    }
}

fn checked_at_ms_now() -> i64 {
    vigilrec_config::clock::wall_ms()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

fn resolve_plugin_url(base: &str, rel: &str) -> Result<String, String> {
    let r = rel.trim();
    if r.is_empty() {
        return Err("插件资源地址为空".into());
    }
    let url = if r.starts_with("http://") || r.starts_with("https://") {
        r.to_string()
    } else {
        if r.starts_with('/') || r.split('/').any(|seg| seg == "..") {
            return Err(format!("插件资源相对地址非法：`{r}`"));
        }
        format!("{}/{}", base.trim_end_matches('/'), r)
    };
    vigilrec_config::security::validate_outbound_url(&url)
        .map(|_| url)
        .map_err(|e| format!("插件资源地址非法：{e}"))
}

async fn fetch_bytes(
    http: &Arc<dyn HttpClient>,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let headers: vigilrec_net::Headers = vec![("accept".into(), "*/*".into())];
    let resp = tokio::time::timeout(
        Duration::from_secs(FETCH_TIMEOUT_SECS),
        http.get(url, &headers),
    )
    .await
    .map_err(|_| format!("请求超时（{FETCH_TIMEOUT_SECS}s）：{url}"))?
    .map_err(|e| format!("请求失败：{e}"))?;
    if !resp.is_success() {
        return Err(format!("HTTP {}：{url}", resp.status));
    }
    if resp.body.len() > max_bytes {
        return Err(format!(
            "响应 {} 字节超过上限 {max_bytes}：{url}",
            resp.body.len()
        ));
    }
    Ok(resp.body)
}

fn build_adapter_list(
    plugins: &BTreeMap<String, PluginEntry>,
    sidecar_dir: Option<&Path>,
) -> Vec<Arc<dyn SourceAdapter>> {
    let builtin = AdapterRegistry::builtin_adapters();
    let mut out: Vec<Arc<dyn SourceAdapter>> = Vec::new();
    let mut names: BTreeSet<&'static str> = BTreeSet::new();
    let mut generic_override: Option<Arc<dyn SourceAdapter>> = None;
    let mut builtin_generic: Option<Arc<dyn SourceAdapter>> = None;

    // 1) 插件提供的 wasm / declarative 适配器（覆盖同名 builtin）。
    for entry in plugins.values() {
        let adapter: Option<Arc<dyn SourceAdapter>> = match entry.manifest.adapter {
            PluginAdapterKind::Builtin => None,
            PluginAdapterKind::Declarative => {
                let spec = SidecarManifest {
                    id: entry.manifest.id.clone(),
                    hosts: entry.manifest.hosts.clone(),
                    stream_template: entry.manifest.stream_template.clone(),
                    kind: entry.manifest.stream_kind,
                };
                match spec.validate() {
                    Ok(()) => Some(Arc::new(DeclarativeAdapter::from_validated(spec))),
                    Err(e) => {
                        tracing::warn!(id = %entry.manifest.id, error = %e, "声明式插件校验失败，忽略");
                        None
                    }
                }
            }
            PluginAdapterKind::Wasm => {
                let Some(dir) = entry.dir.as_deref() else {
                    tracing::warn!(id = %entry.manifest.id, "内置 manifest 声明 wasm 但无本地目录，忽略");
                    continue;
                };
                let file = entry.manifest.wasm.as_deref().unwrap_or("adapter.wasm");
                match std::fs::read(dir.join(file)) {
                    Ok(bytes) if bytes.len() <= MAX_WASM_BYTES => {
                        Some(Arc::new(WasmAdapter::new(entry.manifest.clone(), bytes)))
                    }
                    Ok(bytes) => {
                        tracing::warn!(id = %entry.manifest.id, bytes = bytes.len(), "WASM 过大，忽略");
                        None
                    }
                    Err(e) => {
                        tracing::warn!(id = %entry.manifest.id, path = %dir.join(file).display(), error = %e, "WASM 读取失败，忽略");
                        None
                    }
                }
            }
        };
        if let Some(adapter) = adapter {
            if adapter.name() == "generic" {
                generic_override = Some(adapter);
            } else if names.insert(adapter.name()) {
                out.push(adapter);
            }
        }
    }

    // 2) 未被插件覆盖的内置适配器（generic 留到最后）。
    for adapter in builtin {
        let name = adapter.name();
        if name == "generic" {
            builtin_generic = Some(adapter);
            continue;
        }
        if names.insert(name) {
            out.push(adapter);
        }
    }

    // 3) 旧侧载（data/adapters/*.yml）继续兼容，插在 generic 前。
    if let Some(dir) = sidecar_dir {
        let reserved: Vec<&str> = names.iter().copied().collect();
        for adapter in crate::sidecar::load(dir, &reserved) {
            if adapter.name() != "generic" && names.insert(adapter.name()) {
                out.push(adapter);
            }
        }
    }

    // 4) generic 永远最后。
    if let Some(g) = generic_override.or(builtin_generic) {
        if names.insert(g.name()) {
            out.push(g);
        }
    }
    out
}

// ─────────────────────────── WASM ABI ───────────────────────────
//
// 宿主导入（module `env`）：
//   log(level: i32, ptr: i32, len: i32)
//   http(leg: i32, method_ptr: i32, method_len: i32,
//        url_ptr: i32, url_len: i32,
//        headers_ptr: i32, headers_len: i32,
//        body_ptr: i32, body_len: i32) -> i32
//     headers 是 JSON 对象字符串；返回 response JSON 的字节数并缓存在宿主里：
//     {"ok":true,"status":200,"headers":[[k,v]],"body_b64":"..."} 或 {"ok":false,"error":"..."}
//   response_read(dst_ptr: i32) -> i32  把上次 http 响应拷进 wasm 内存，返回长度
//
// 插件导出：
//   memory
//   alloc(len: i32) -> i32
//   probe(req_ptr: i32, req_len: i32) -> i64  打包 (len << 32) | ptr
//   resolve(req_ptr: i32, req_len: i32) -> i64
//
// 请求 JSON：
//   {"op":"probe|resolve","platform":"...","plugin":{"id","version"},
//    "room":{"url","name","platform"},"config":{...},"known_source_id":...,
//    "known_host_name":..., "probe":{...}}
//
// 响应 JSON：
//   probe:  {"status":"live","raw_status":...,"flags":0,"title":"","streamer":"","cover":null,"opaque":{...}}
//   resolve: {"type":"hls|flv|rtmp|direct","url":"...","headers":{...},
//             "proxy":"direct|api|cdn|browse","alternates":[],"variant":"first|highest|max_height:720","container":"mp4|ts"}

struct WasmHostState {
    ctx: AdapterCtx,
    handle: tokio::runtime::Handle,
    last_response: Vec<u8>,
}

/// WASM 沙箱适配器。
struct WasmAdapter {
    manifest: PluginManifest,
    wasm: Arc<Vec<u8>>,
}

impl WasmAdapter {
    fn new(manifest: PluginManifest, wasm: Vec<u8>) -> Self {
        Self {
            manifest,
            wasm: Arc::new(wasm),
        }
    }

    fn host_matches(&self, url: &str) -> bool {
        if self.manifest.hosts.is_empty() {
            return url.starts_with(&format!("{}://", self.manifest.id));
        }
        let Some(host) = url_host(url) else {
            return false;
        };
        self.manifest
            .hosts
            .iter()
            .any(|h| host == *h || host.ends_with(&format!(".{}", h.trim())))
    }

    fn request(
        &self,
        op: &str,
        ctx: &AdapterCtx,
        room: &RoomRef<'_>,
        probe: Option<&Probe>,
    ) -> serde_json::Value {
        let cfg = ctx
            .platform_cfg()
            .map(|c| serde_json::to_value(c).unwrap_or_default());
        let probe_json = probe.map(|p| {
            serde_json::json!({
                "status": p.status.as_str(),
                "raw_status": p.raw_status,
                "title": p.title,
                "streamer": p.streamer,
                "cover": p.cover,
                "opaque": p.opaque.as_ref().map(|d| &d.0),
            })
        });
        serde_json::json!({
            "op": op,
            "platform": room.platform,
            "plugin": {"id": self.manifest.id, "version": self.manifest.version},
            "room": {"url": room.url, "name": room.name, "platform": room.platform},
            "config": cfg,
            "known_source_id": ctx.known_source_id,
            "known_host_name": ctx.known_host_name,
            "probe": probe_json,
        })
    }

    async fn invoke(
        &self,
        op: &str,
        ctx: &AdapterCtx,
        req: &serde_json::Value,
    ) -> Result<String, SourceError> {
        let wasm = Arc::clone(&self.wasm);
        let ctx = ctx.clone();
        let op = op.to_string();
        let req = serde_json::to_vec(req)
            .map_err(|e| SourceError::Upstream(format!("插件请求序列化失败：{e}")))?;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|e| SourceError::Upstream(format!("WASM 插件需要 tokio 运行时：{e}")))?;
        tokio::task::spawn_blocking(move || run_wasm(&wasm, &op, &req, &ctx, &handle))
            .await
            .map_err(|e| SourceError::Upstream(format!("WASM 插件执行失败：{e}")))?
    }
}

#[async_trait]
impl SourceAdapter for WasmAdapter {
    fn name(&self) -> &'static str {
        // 插件 id 在 load 时只会有有限个（≤ 64），泄漏量有界；与 DeclarativeAdapter 同策略。
        static NAMES: RwLock<BTreeMap<String, &'static str>> = RwLock::new(BTreeMap::new());
        if let Some(n) = NAMES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.manifest.id)
            .copied()
        {
            return n;
        }
        let leaked: &'static str = Box::leak(self.manifest.id.clone().into_boxed_str());
        let mut g = NAMES
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.entry(self.manifest.id.clone()).or_insert(leaked)
    }

    fn matches(&self, url: &str) -> bool {
        self.host_matches(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        if !self.host_matches(room.url) {
            return Err(SourceError::Unsupported(format!(
                "插件 `{}` 不负责该主机: {}",
                self.manifest.id, room.url
            )));
        }
        let req = self.request("probe", ctx, room, None);
        let text = self.invoke("probe", ctx, &req).await?;
        let resp: WasmProbeResponse = serde_json::from_str(&text).map_err(|e| {
            SourceError::Upstream(format!("WASM probe 响应不是合法 JSON：{e}: {text}"))
        })?;
        let status = if let Some(s) = resp.status.as_deref() {
            LiveStatus::parse(s)
                .ok_or_else(|| SourceError::Upstream(format!("WASM probe 返回未知状态 `{s}`")))?
        } else if let Some(live) = resp.live {
            if live {
                LiveStatus::Public
            } else {
                LiveStatus::Offline
            }
        } else {
            LiveStatus::Unknown
        };
        let mut flags = ProbeFlags::NONE;
        if resp.flags & 1 != 0 {
            flags.insert(ProbeFlags::BLOCKED);
        }
        if resp.flags & 2 != 0 {
            flags.insert(ProbeFlags::RESTRICTED);
        }
        if resp.flags & 4 != 0 {
            flags.insert(ProbeFlags::POINT);
        }
        Ok(Probe {
            status,
            raw_status: resp.raw_status,
            flags,
            title: resp.title,
            streamer: if resp.streamer.is_empty() {
                room.name.to_string()
            } else {
                resp.streamer
            },
            cover: resp.cover,
            opaque: resp.opaque.map(ProbeData),
        })
    }

    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        let room = RoomRef {
            platform: &self.manifest.id,
            url: "",
            name: &probe.streamer,
        };
        let req = self.request("resolve", ctx, &room, Some(probe));
        let text = self.invoke("resolve", ctx, &req).await?;
        let plan: WasmPlanResponse = serde_json::from_str(&text).map_err(|e| {
            SourceError::Upstream(format!("WASM resolve 响应不是合法 JSON：{e}: {text}"))
        })?;
        plan.into_plan()
    }
}

#[derive(Debug, Default, Deserialize)]
struct WasmProbeResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    live: Option<bool>,
    #[serde(default)]
    raw_status: Option<String>,
    #[serde(default)]
    flags: u32,
    #[serde(default)]
    title: String,
    #[serde(default)]
    streamer: String,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    opaque: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct WasmPlanResponse {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    alternates: Vec<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    container: Option<String>,
}

impl WasmPlanResponse {
    fn into_plan(self) -> Result<StreamPlan, SourceError> {
        let headers: Vec<(String, String)> = self.headers.into_iter().collect();
        let proxy = parse_proxy(self.proxy.as_deref().unwrap_or("direct"))?;
        match self.kind.as_str() {
            "hls" => Ok(StreamPlan::Hls(HlsPlan {
                url: self.url,
                alternates: self.alternates,
                headers,
                proxy,
                keys: HlsKeys::PLAIN,
                variant: parse_variant(self.variant.as_deref().unwrap_or("highest"))?,
            })),
            "flv" => Ok(StreamPlan::Flv(FlvPlan {
                url: self.url,
                headers,
                proxy,
            })),
            "rtmp" => Ok(StreamPlan::Rtmp(RtmpPlan {
                url: self.url,
                headers,
                proxy,
            })),
            "direct" => Ok(StreamPlan::Direct(DirectPlan {
                url: self.url,
                headers,
                proxy,
                container: parse_container(self.container.as_deref().unwrap_or("mp4")),
            })),
            other => Err(SourceError::Unsupported(format!(
                "WASM 插件返回未知取流类型 `{other}`"
            ))),
        }
    }
}

fn parse_proxy(s: &str) -> Result<ProxyLeg, SourceError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "direct" => Ok(ProxyLeg::Direct),
        "api" => Ok(ProxyLeg::Api),
        "cdn" => Ok(ProxyLeg::Cdn),
        "browse" => Ok(ProxyLeg::Browse),
        other => Err(SourceError::Unsupported(format!("未知代理腿 `{other}`"))),
    }
}

fn parse_variant(s: &str) -> Result<VariantPolicy, SourceError> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "first" => Ok(VariantPolicy::First),
        "highest" => Ok(VariantPolicy::HighestBitrate),
        _ => t
            .strip_prefix("max_height:")
            .and_then(|n| n.parse::<u32>().ok())
            .map(VariantPolicy::MaxHeight)
            .ok_or_else(|| SourceError::Unsupported(format!("未知变体策略 `{s}`"))),
    }
}

fn parse_container(s: &str) -> Container {
    match s.trim().to_ascii_lowercase().as_str() {
        "mp4" => Container::Mp4,
        "ts" => Container::Ts,
        _ => Container::Unknown,
    }
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    let host = host.trim().to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn read_mem<'a>(
    caller: &'a wasmi::Caller<'a, WasmHostState>,
    ptr: i32,
    len: i32,
) -> Result<&'a [u8], String> {
    let p = usize::try_from(ptr).map_err(|_| "wasm 指针为负".to_string())?;
    let l = usize::try_from(len).map_err(|_| "wasm 长度为负".to_string())?;
    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
        return Err("wasm 缺少 memory 导出".into());
    };
    let data = mem.data(caller);
    let end = p
        .checked_add(l)
        .ok_or_else(|| "wasm 指针溢出".to_string())?;
    data.get(p..end).ok_or_else(|| "wasm 内存越界".to_string())
}

#[allow(clippy::too_many_arguments)]
fn host_http_call(
    mut caller: wasmi::Caller<'_, WasmHostState>,
    leg: i32,
    method_ptr: i32,
    method_len: i32,
    url_ptr: i32,
    url_len: i32,
    headers_ptr: i32,
    headers_len: i32,
    body_ptr: i32,
    body_len: i32,
) -> i32 {
    let result = (|| -> Result<Vec<u8>, String> {
        let method = String::from_utf8(read_mem(&caller, method_ptr, method_len)?.to_vec())
            .map_err(|_| "method 不是 UTF-8".to_string())?;
        let url = String::from_utf8(read_mem(&caller, url_ptr, url_len)?.to_vec())
            .map_err(|_| "url 不是 UTF-8".to_string())?;
        let headers_text = String::from_utf8(read_mem(&caller, headers_ptr, headers_len)?.to_vec())
            .map_err(|_| "headers 不是 UTF-8".to_string())?;
        let body = if body_len > 0 {
            read_mem(&caller, body_ptr, body_len)?.to_vec()
        } else {
            Vec::new()
        };
        vigilrec_config::security::validate_outbound_url(&url)
            .map_err(|e| format!("出站地址非法：{e}"))?;
        let mut headers: vigilrec_net::Headers = if headers_text.trim().is_empty() {
            Vec::new()
        } else {
            let map: BTreeMap<String, String> = serde_json::from_str(&headers_text)
                .map_err(|e| format!("headers 不是 JSON 对象：{e}"))?;
            map.into_iter().collect()
        };
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
        {
            headers.push(("accept".into(), "*/*".into()));
        }
        let profile_leg = match leg {
            1 => vigilrec_config::ProfileLeg::Cdn,
            2 => vigilrec_config::ProfileLeg::Browse,
            3 => vigilrec_config::ProfileLeg::Upload,
            _ => vigilrec_config::ProfileLeg::Api,
        };
        let client = caller.data().ctx.http_for(profile_leg);
        let handle = caller.data().handle.clone();
        let method_upper = method.trim().to_ascii_uppercase();
        let fut = async move {
            match method_upper.as_str() {
                "GET" => client
                    .get(&url, &headers)
                    .await
                    .map(Some)
                    .map_err(|e| e.to_string()),
                "POST" => client
                    .post(&url, &headers, body)
                    .await
                    .map(Some)
                    .map_err(|e| e.to_string()),
                "HEAD" => client
                    .head(&url, &headers)
                    .await
                    .map(|status| {
                        Some(vigilrec_net::HttpResponse {
                            status,
                            body: Vec::new(),
                            headers: Vec::new(),
                        })
                    })
                    .map_err(|e| e.to_string()),
                other => Err(format!("不支持的 HTTP 方法 `{other}`")),
            }
        };
        let resp = handle
            .block_on(fut)
            .map_err(|e| format!("HTTP 请求失败：{e}"))?;
        let Some(resp) = resp else {
            return Err("HTTP 请求未返回响应".into());
        };
        let body_b64 = base64_encode(&resp.body);
        let headers_json: Vec<[String; 2]> = resp
            .headers
            .iter()
            .map(|(k, v)| [k.clone(), v.clone()])
            .collect();
        let out = serde_json::json!({
            "ok": resp.is_success(),
            "status": resp.status,
            "headers": headers_json,
            "body_b64": body_b64,
        });
        serde_json::to_vec(&out).map_err(|e| format!("响应序列化失败：{e}"))
    })();
    let payload = match result {
        Ok(bytes) => bytes,
        Err(e) => serde_json::to_vec(&serde_json::json!({
            "ok": false,
            "status": 0,
            "error": e,
        }))
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"internal\"}".to_vec()),
    };
    let len = i32::try_from(payload.len()).unwrap_or(i32::MAX);
    caller.data_mut().last_response = payload;
    len
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn host_response_read(mut caller: wasmi::Caller<'_, WasmHostState>, dst_ptr: i32) -> i32 {
    let data = caller.data().last_response.clone();
    let len = i32::try_from(data.len()).unwrap_or(i32::MAX);
    let Ok(dst) = usize::try_from(dst_ptr) else {
        return 0;
    };
    let Some(wasmi::Extern::Memory(mem)) = caller.get_export("memory") else {
        return 0;
    };
    let mem_data = mem.data_mut(&mut caller);
    let Some(end) = dst.checked_add(data.len()) else {
        return 0;
    };
    if end > mem_data.len() {
        return 0;
    }
    mem_data[dst..end].copy_from_slice(&data);
    len
}

type WasmResult<T> = Result<T, String>;

fn run_wasm(
    wasm: &[u8],
    op: &str,
    req: &[u8],
    ctx: &AdapterCtx,
    handle: &tokio::runtime::Handle,
) -> Result<String, SourceError> {
    let inner = || -> WasmResult<String> {
        let engine = wasmi::Engine::default();
        let module =
            wasmi::Module::new(&engine, wasm).map_err(|e| format!("WASM 模块非法：{e}"))?;
        let mut store = wasmi::Store::new(
            &engine,
            WasmHostState {
                ctx: ctx.clone(),
                handle: handle.clone(),
                last_response: Vec::new(),
            },
        );
        let mut linker = wasmi::Linker::<WasmHostState>::new(&engine);
        linker
            .func_wrap(
                "env",
                "log",
                |caller: wasmi::Caller<'_, WasmHostState>,
                 level: i32,
                 ptr: i32,
                 len: i32| {
                    if let Ok(bytes) = read_mem(&caller, ptr, len) {
                        let msg = String::from_utf8_lossy(bytes);
                        match level {
                            0 => tracing::debug!(target: "platform_wasm", "[{}] {msg}", caller.data().ctx.platform),
                            1 => tracing::info!(target: "platform_wasm", "[{}] {msg}", caller.data().ctx.platform),
                            _ => tracing::warn!(target: "platform_wasm", "[{}] {msg}", caller.data().ctx.platform),
                        }
                    }
                },
            )
            .map_err(|e| format!("注册 env.log 失败：{e}"))?;
        linker
            .func_wrap("env", "http", host_http_call)
            .map_err(|e| format!("注册 env.http 失败：{e}"))?;
        linker
            .func_wrap("env", "response_read", host_response_read)
            .map_err(|e| format!("注册 env.response_read 失败：{e}"))?;
        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|e| format!("WASM 实例化失败：{e}"))?
            .start(&mut store)
            .map_err(|e| format!("WASM start 失败：{e}"))?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| "WASM 缺少 memory 导出".to_string())?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "alloc")
            .map_err(|e| format!("WASM 缺少 alloc 导出：{e}"))?;
        let req_len = i32::try_from(req.len()).map_err(|_| "请求过大".to_string())?;
        let req_ptr = alloc
            .call(&mut store, req_len)
            .map_err(|e| format!("WASM alloc 失败：{e}"))?;
        let req_ptr = usize::try_from(req_ptr).map_err(|_| "alloc 返回负指针".to_string())?;
        let req_end = req_ptr
            .checked_add(req.len())
            .ok_or_else(|| "请求指针溢出".to_string())?;
        {
            let mem = memory.data_mut(&mut store);
            if req_end > mem.len() {
                return Err("alloc 返回的缓冲区太小".into());
            }
            mem[req_ptr..req_end].copy_from_slice(req);
        }
        let func = instance
            .get_typed_func::<(i32, i32), i64>(&store, op)
            .map_err(|e| format!("WASM 缺少 `{op}` 导出：{e}"))?;
        let packed = func
            .call(
                &mut store,
                (i32::try_from(req_ptr).unwrap_or(i32::MAX), req_len),
            )
            .map_err(|e| format!("WASM `{op}` 执行失败：{e}"))?;
        let ptr = (packed as u64 & 0xffff_ffff) as usize;
        let len = ((packed as u64) >> 32) as usize;
        if len == 0 {
            return Err(format!("WASM `{op}` 返回空响应"));
        }
        let mem = memory.data(&store);
        let end = ptr
            .checked_add(len)
            .ok_or_else(|| "响应指针溢出".to_string())?;
        let bytes = mem
            .get(ptr..end)
            .ok_or_else(|| "WASM 响应指针越界".to_string())?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "WASM 响应不是 UTF-8".to_string())
    };
    inner().map_err(|e| SourceError::Upstream(format!("WASM 插件错误：{e}")))
}

// ─────────────────────────── 全局句柄（HTTP/校验用） ───────────────────────────

static GLOBAL: std::sync::OnceLock<RwLock<Option<std::sync::Weak<PluginManager>>>> =
    std::sync::OnceLock::new();

fn global_slot() -> &'static RwLock<Option<std::sync::Weak<PluginManager>>> {
    GLOBAL.get_or_init(|| RwLock::new(None))
}

/// 装配层在创建 AppState/Engine 时登记全局插件管理器（供白名单/能力矩阵查询插件平台）。
pub fn install_global(manager: &Arc<PluginManager>) {
    let mut g = global_slot()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *g = Some(Arc::downgrade(manager));
}

/// 测试夹具用：清掉全局句柄，避免污染其它测试。
pub fn clear_global() {
    let mut g = global_slot()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *g = None;
}

fn global_manager() -> Option<Arc<PluginManager>> {
    global_slot()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
}

/// 全局注册的插件快照；未安装时为空。
#[must_use]
pub fn global_plugins() -> Vec<PluginEntry> {
    global_manager().map_or_else(Vec::new, |m| m.snapshot())
}

/// 全局插件查找。
#[must_use]
pub fn global_plugin(id: &str) -> Option<PluginEntry> {
    global_manager().and_then(|m| m.find(id))
}

/// 某个 id 是否是已知的平台插件（内置清单或本地插件）。
#[must_use]
pub fn global_known(id: &str) -> bool {
    if let Some(m) = global_manager() {
        return m.find(id).is_some();
    }
    BUNDLED_MANIFESTS
        .iter()
        .any(|(_, text)| serde_yaml::from_str::<PluginManifest>(text).is_ok_and(|m| m.id == id))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bundled_manifests_are_all_valid_1_0_0() {
        assert_eq!(BUNDLED_MANIFESTS.len(), 14);
        for (id, text) in BUNDLED_MANIFESTS {
            let m: PluginManifest = serde_yaml::from_str(text).unwrap();
            m.validate().unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(m.version, "1.0.0", "{id} 版本必须是 1.0.0");
        }
    }

    #[test]
    fn semver_ordering() {
        assert!(parse_version("1.0.1").unwrap() > parse_version("1.0.0").unwrap());
        assert!(parse_version("1.10.0").unwrap() > parse_version("1.9.9").unwrap());
        assert!(parse_version("1.0").is_err());
    }

    #[test]
    fn manifest_rejects_bad_wasm_path_and_bad_version() {
        let mut m = PluginManifest {
            schema: 1,
            id: "demo".into(),
            name: "Demo".into(),
            version: "1.0.0".into(),
            kind: PluginKind::Platform,
            description: String::new(),
            hosts: vec![],
            adapter: PluginAdapterKind::Wasm,
            stream_template: String::new(),
            stream_kind: StreamKind::Hls,
            wasm: Some("../evil.wasm".into()),
            protocols: vec!["hls".into()],
        };
        assert!(m.validate().is_err());
        m.wasm = Some("adapter.wasm".into());
        m.version = "1.0".into();
        assert!(m.validate().is_err());
    }

    #[test]
    fn manager_loads_bundled_and_hot_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = PluginManager::load(dir.path().to_path_buf(), None);
        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 14);
        for p in &snap {
            assert_eq!(p.manifest.version, "1.0.0");
            assert_eq!(p.source, "bundled");
        }
        assert!(mgr.find("douyin").is_some());
        let reg = mgr.registry();
        assert_eq!(reg.names().len(), 14);
        assert_eq!(reg.names().last(), Some(&"generic"));
    }

    #[test]
    fn local_manifest_overrides_bundled_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let pdir = dir.path().join("douyin");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("manifest.yml"),
            r#"schema: 1
id: douyin
name: 抖音
version: "1.0.1"
kind: platform
description: test
hosts: [live.douyin.com]
adapter: builtin
"#,
        )
        .unwrap();
        let mgr = PluginManager::load(dir.path().to_path_buf(), None);
        let p = mgr.find("douyin").unwrap();
        assert_eq!(p.manifest.version, "1.0.1");
        assert_eq!(p.source, "local");
        // 版本低于内置时保留内置兜底。
        std::fs::write(
            pdir.join("manifest.yml"),
            r#"schema: 1
id: douyin
name: 抖音
version: "0.9.0"
kind: platform
description: old
hosts: []
adapter: builtin
"#,
        )
        .unwrap();
        let mgr = PluginManager::load(dir.path().to_path_buf(), None);
        assert_eq!(mgr.find("douyin").unwrap().manifest.version, "1.0.0");
    }

    /// 构造一个最小 WASM fixture：alloc/probe/resolve 导出，data 区返回静态 JSON。
    fn wat_fixture(probe_json: &str, resolve_json: &str, call_http: bool) -> Vec<u8> {
        let p = probe_json.replace('"', "\\\"");
        let r = resolve_json.replace('"', "\\\"");
        let probe_at = 1024usize;
        let resolve_at = probe_at + probe_json.len().max(1) + 16;
        let method_at = resolve_at + resolve_json.len().max(1) + 16;
        let url = "https://example.com/ping";
        let http_call = if call_http {
            format!(
                r#"(call $http
                    (i32.const 0)
                    (i32.const {method_at}) (i32.const 3)
                    (i32.const {url_at}) (i32.const {url_len})
                    (i32.const 0) (i32.const 0)
                    (i32.const 0) (i32.const 0))
                drop"#,
                url_at = method_at + 16,
                url_len = url.len(),
            )
        } else {
            String::new()
        };
        let wat = format!(
            r#"(module
  (import "env" "log" (func $log (param i32 i32 i32)))
  (import "env" "http" (func $http (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
  (import "env" "response_read" (func $read (param i32) (result i32)))
  (memory (export "memory") 16)
  (data (i32.const {probe_at}) "{p}")
  (data (i32.const {resolve_at}) "{r}")
  (data (i32.const {method_at}) "GET")
  (data (i32.const {url_at}) "{url}")
  (func (export "alloc") (param $len i32) (result i32)
    (i32.const 16384))
  (func (export "probe") (param $ptr i32) (param $len i32) (result i64)
    (i64.or (i64.shl (i64.extend_i32_u (i32.const {plen})) (i64.const 32)) (i64.const {probe_at})))
  (func (export "resolve") (param $ptr i32) (param $len i32) (result i64)
    {http_call}
    (i64.or (i64.shl (i64.extend_i32_u (i32.const {rlen})) (i64.const 32)) (i64.const {resolve_at})))
)"#,
            plen = probe_json.len(),
            rlen = resolve_json.len(),
            url_at = method_at + 16,
        );
        wat::parse_str(wat).unwrap()
    }

    #[derive(Default)]
    struct MockHttp {
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HttpClient for MockHttp {
        async fn get(
            &self,
            url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            self.calls.lock().unwrap().push(format!("GET {url}"));
            Ok(vigilrec_net::HttpResponse {
                status: 200,
                body: br#"{"live":true}"#.to_vec(),
                headers: vec![("content-type".into(), "application/json".into())],
            })
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Ok(200)
        }
        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    #[test]
    fn wasm_runtime_runs_probe_resolve_and_host_http() {
        let probe_json = r#"{"status":"live","title":"T","streamer":"S"}"#;
        let resolve_json = r#"{"type":"hls","url":"https://cdn.example/live.m3u8","proxy":"cdn"}"#;
        let wasm = wat_fixture(probe_json, resolve_json, true);
        let manifest = PluginManifest {
            schema: 1,
            id: "wasmtest".into(),
            name: "WasmTest".into(),
            version: "1.0.0".into(),
            kind: PluginKind::Platform,
            description: String::new(),
            hosts: vec!["example.com".into()],
            adapter: PluginAdapterKind::Wasm,
            stream_template: String::new(),
            stream_kind: StreamKind::Hls,
            wasm: Some("adapter.wasm".into()),
            protocols: vec!["hls".into()],
        };
        let adapter = WasmAdapter::new(manifest, wasm);
        let mock = Arc::new(MockHttp::default());
        let ctx = AdapterCtx::bare(
            mock.clone() as Arc<dyn HttpClient>,
            Arc::new(vigilrec_config::Config::default()),
            "wasmtest",
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let room = RoomRef {
            platform: "wasmtest",
            url: "https://example.com/room",
            name: "Host",
        };
        let probe = rt.block_on(adapter.probe(&ctx, &room)).unwrap();
        assert_eq!(probe.status, LiveStatus::Public);
        assert_eq!(probe.title, "T");
        let plan = rt.block_on(adapter.resolve(&ctx, &probe)).unwrap();
        let StreamPlan::Hls(hls) = plan else {
            panic!("expected hls plan");
        };
        assert_eq!(hls.url, "https://cdn.example/live.m3u8");
        assert_eq!(hls.proxy, ProxyLeg::Cdn);
        let calls = mock.calls.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            &["GET https://example.com/ping".to_string()]
        );
    }

    #[test]
    fn index_url_resolution_rejects_traversal() {
        assert!(resolve_plugin_url("https://x.example/platforms", "../a").is_err());
        assert!(resolve_plugin_url("https://x.example/platforms", "/abs").is_err());
        assert_eq!(
            resolve_plugin_url("https://x.example/platforms", "douyin/manifest.yml").unwrap(),
            "https://x.example/platforms/douyin/manifest.yml"
        );
    }

    struct IndexMock {
        files: std::collections::BTreeMap<String, Vec<u8>>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HttpClient for IndexMock {
        async fn get(
            &self,
            url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            self.calls.lock().unwrap().push(url.to_string());
            match self.files.get(url) {
                Some(body) => Ok(vigilrec_net::HttpResponse {
                    status: 200,
                    body: body.clone(),
                    headers: Vec::new(),
                }),
                None => Ok(vigilrec_net::HttpResponse {
                    status: 404,
                    body: Vec::new(),
                    headers: Vec::new(),
                }),
            }
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Ok(200)
        }
        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    #[test]
    fn update_from_index_installs_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_bytes = b"schema: 1\nid: douyin\nname: \xe6\x8a\x96\xe9\x9f\xb3\nversion: \"1.0.1\"\nkind: platform\ndescription: updated\nhosts: []\nadapter: builtin\n".to_vec();
        let manifest_sha = sha256_hex(&manifest_bytes);
        let index = serde_json::json!({
            "schema": 1,
            "plugins": [{
                "id": "douyin",
                "name": "抖音",
                "version": "1.0.1",
                "kind": "platform",
                "adapter": "builtin",
                "manifest_url": "douyin/manifest.yml",
                "manifest_sha256": manifest_sha,
            }]
        });
        let base = "https://raw.example/platforms";
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            format!("{base}/index.json"),
            serde_json::to_vec(&index).unwrap(),
        );
        files.insert(format!("{base}/douyin/manifest.yml"), manifest_bytes);
        let mock = Arc::new(IndexMock {
            files,
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let manager = PluginManager::load(dir.path().to_path_buf(), None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let report = rt
            .block_on(manager.update_from_index(base, &(mock.clone() as Arc<dyn HttpClient>)))
            .unwrap();
        assert_eq!(report.checked, 1);
        assert_eq!(report.updated.len(), 1);
        assert_eq!(report.updated[0].from, "1.0.0");
        assert_eq!(report.updated[0].to, "1.0.1");
        let p = manager.find("douyin").unwrap();
        assert_eq!(p.manifest.version, "1.0.1");
        assert_eq!(p.source, "local");
        assert!(dir.path().join("douyin/manifest.yml").is_file());
        // 再次检查同版本：跳过，不重复下载 manifest。
        let calls_before = mock.calls.lock().unwrap().len();
        let report2 = rt
            .block_on(manager.update_from_index(base, &(mock.clone() as Arc<dyn HttpClient>)))
            .unwrap();
        assert!(report2.updated.is_empty());
        assert_eq!(report2.skipped, 1);
        // 只多了一次 index.json 请求。
        assert_eq!(mock.calls.lock().unwrap().len(), calls_before + 1);
    }
}
