//! ffmpeg 自动下载/更新（对齐 `docs/2-分层设计/17-横切基础设施.md` §13.3）。
//!
//! 这一层的存在理由：**用户不该被要求自己装 ffmpeg**。但「自动下载」一旦做错，
//! 后果比没有更糟——下载半截的二进制替换掉能用的那一份，用户看到的是「录制
//! 突然全挂，日志里什么都没有」。所以这里把四件事钉死：
//!
//! 1. **只替换自己装的副本**。`tools/ffmpeg-build.json` 标记文件记录 sha256 /
//!    平台轨 / 变体 / 换入文件清单。没有标记的 `tools/ffmpeg` 是用户手动放的，
//!    永远不动它（用户可能放的是带特殊编译选项的定制版）。
//! 2. **空闲才替换**。`proc::in_use()` 计数非 0 时轮询等待
//!    （`IDLE_POLL_INTERVAL=30s`）。Windows 上替换正在执行的文件会
//!    `ERROR_ACCESS_DENIED`，macOS 上是 `ETXTBSY`。
//! 3. **装完先冒烟再删旧**。`ffmpeg -version` 跑不通就把 `.old` 换回来。下载完整
//!    但二进制跑不起来（架构不匹配、缺共享库）是最常见的坏法，且 sha256 校验
//!    拦不住——它只能证明「文件与清单一致」。
//! 4. **串行安装**。两个前端同时点「更新 ffmpeg」会各写一份 tmp 再互相覆盖，
//!    最后标记文件与实际文件对不上。`INSTALL_MUTEX` 是进程内全局锁。
//!
//! 下载本身由装配层注入（[`Downloader`]），本模块不持 HTTP 客户端：依赖方向是
//! `media-ffmpeg → config`，横向依赖 `net` 会让 `net` 反向依赖 `media-ffmpeg`
//! 时成环。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 安装标记文件名（放在 `tools/` 下，与二进制同级）。
pub const MARKER_FILE_NAME: &str = "ffmpeg-build.json";

/// 受管二进制三件套。
pub const MANAGED_BINARIES: [&str; 3] = ["ffmpeg", "ffprobe", "ffplay"];

/// FFmpeg-Builds 构建变体后缀（平台标识之后到扩展名之前的部分）。
///
/// 上游资产命名：`ffmpeg-master-latest-{linux64|linuxarm64|win64|winarm64}-{gpl|lgpl}[-shared].{tar.xz|zip}`。
/// 默认 `-gpl` 静态构建；`-shared` 是共享库旁位形态。
pub const VARIANT_SUFFIXES: [&str; 4] = ["-gpl", "-gpl-shared", "-lgpl", "-lgpl-shared"];

/// 上游单一校验文件名（含全部资产条目）。
pub const CHECKSUMS_NAME: &str = "checksums.sha256";

/// 默认发布源（GitHub release）。
///
/// 国内直连 GitHub 常超时，`RELEASE_MIRROR` 让用户配镜像前缀（如
/// `https://ghproxy.example/`），拼成 `<mirror>/<base>/<asset>`。
pub const RELEASE_BASE: &str = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest";

/// 空闲轮询间隔：每 30s 看一次有没有 ffmpeg 在跑。
///
/// 更密没有意义——一次录制持续几小时，早 10 秒换上去也不会有人察觉；而更密
/// 的轮询会在录制期间持续唤醒进程。
pub const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// 分段并行下载的段数上限。
///
/// 8 段是「能跑满千兆」与「不给镜像站造成压力」的折中。再多在多数镜像上
/// 会被限速甚至 429。
pub const PARALLEL_PARTS: u64 = 8;

/// 小于这个大小不分段（分段的固定开销比收益大）。
pub const PARALLEL_MIN_BYTES: u64 = 4 * vigilrec_config::units::MB;

/// 安装后冒烟检查超时。
pub const SMOKE_TIMEOUT: Duration = Duration::from_secs(20);

/// 解包超时（7z / tar 解开 100MB 压缩包在慢盘上要几十秒）。
pub const EXTRACT_TIMEOUT: Duration = Duration::from_secs(300);

/// 安装过程中的临时文件序号（同进程内多次安装不撞名）。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 安装串行锁（进程内全局）。
static INSTALL_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// 安装错误。
#[derive(Debug, Error)]
pub enum ReleaseError {
    /// 当前平台没有可下载的发布资产。
    #[error("当前平台不支持自动下载 FFmpeg（{os}/{arch}）")]
    UnsupportedPlatform { os: String, arch: String },
    /// 平台轨 / 变体不在白名单内。
    #[error("不支持的目标：{0}")]
    BadTarget(String),
    /// 下载失败。
    #[error("下载失败：{0}")]
    Download(String),
    /// sha256 不符。
    #[error("校验失败：期望 {expected}，实际 {actual}")]
    HashMismatch { expected: String, actual: String },
    /// 缺少校验串。
    #[error("发布源未提供 {0} 的 sha256，拒绝安装")]
    MissingChecksum(String),
    /// 解包失败。
    #[error("解包失败：{0}")]
    Extract(String),
    /// 冒烟检查失败（新二进制跑不起来）。
    #[error("冒烟检查失败：{0}")]
    Smoke(String),
    /// IO 错误。
    #[error("{path} 操作失败：{detail}")]
    Io { path: String, detail: String },
    /// 等待空闲超时（仍有录制在跑）。
    #[error("等待 ffmpeg 空闲超时（{waited_secs}s）")]
    StillBusy { waited_secs: u64 },
}

impl ReleaseError {
    /// 稳定错误码（供 API/日志聚合）。
    pub fn code(&self) -> &'static str {
        match self {
            ReleaseError::UnsupportedPlatform { .. } => "ffmpeg.unsupported_platform",
            ReleaseError::BadTarget(_) => "ffmpeg.bad_target",
            ReleaseError::Download(_) => "ffmpeg.download_failed",
            ReleaseError::HashMismatch { .. } => "ffmpeg.hash_mismatch",
            ReleaseError::MissingChecksum(_) => "ffmpeg.missing_checksum",
            ReleaseError::Extract(_) => "ffmpeg.extract_failed",
            ReleaseError::Smoke(_) => "ffmpeg.smoke_failed",
            ReleaseError::Io { .. } => "ffmpeg.io_failed",
            ReleaseError::StillBusy { .. } => "ffmpeg.still_busy",
        }
    }
}

fn io_err(path: &Path, e: impl std::fmt::Display) -> ReleaseError {
    ReleaseError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    }
}

/// 宿主平台 → `(FFmpeg-Builds 平台标识, 压缩包扩展名)`。
///
/// 对齐上游 release 实际资产：`linux64/linuxarm64`（tar.xz）、
/// `win64/winarm64`（zip）。上游没有 macOS 产物，直接报不支持。
pub fn platform_pair(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    match (os, arch) {
        ("windows", "x86_64") => Some(("win64", "zip")),
        ("windows", "aarch64") => Some(("winarm64", "zip")),
        ("linux", "x86_64") => Some(("linux64", "tar.xz")),
        ("linux", "aarch64") => Some(("linuxarm64", "tar.xz")),
        _ => None,
    }
}

/// 当前宿主的 `(平台标识, 扩展名)`。
pub fn build_platform() -> Option<(&'static str, &'static str)> {
    platform_pair(std::env::consts::OS, std::env::consts::ARCH)
}

/// 当前宿主可选平台轨（首元素 = 宿主默认轨）。
pub fn available_platforms() -> Option<Vec<&'static str>> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some(vec!["win64"]),
        ("windows", "aarch64") => Some(vec!["winarm64"]),
        ("linux", "x86_64") => Some(vec!["linux64"]),
        ("linux", "aarch64") => Some(vec!["linuxarm64"]),
        _ => None,
    }
}

/// 下载目标：平台轨 + 变体 + 压缩包扩展名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSpec {
    pub platform: String,
    pub variant: String,
    pub ext: &'static str,
}

impl AssetSpec {
    /// 远端压缩包文件名 `ffmpeg-master-latest-{platform}{variant}.{ext}`。
    pub fn archive_name(&self) -> String {
        format!(
            "ffmpeg-master-latest-{}{}.{}",
            self.platform, self.variant, self.ext
        )
    }

    /// 校验文件名（上游 release 里是单一 `checksums.sha256`）。
    pub fn checksum_name(&self) -> String {
        CHECKSUMS_NAME.to_string()
    }

    /// 完整下载 URL（含镜像前缀）。
    pub fn archive_url(&self, mirror: &str) -> String {
        join_url(mirror, RELEASE_BASE, &self.archive_name())
    }

    /// 校验串下载 URL。
    pub fn checksum_url(&self, mirror: &str) -> String {
        join_url(mirror, RELEASE_BASE, &self.checksum_name())
    }
}

/// 拼 `[mirror/]base/asset`，去掉多余斜杠。
fn join_url(mirror: &str, base: &str, asset: &str) -> String {
    let m = mirror.trim().trim_end_matches('/');
    let b = base.trim_end_matches('/');
    if m.is_empty() {
        format!("{b}/{asset}")
    } else {
        format!("{m}/{b}/{asset}")
    }
}

/// 解析下载目标：显式请求先过白名单，缺省按「已装标记 → 宿主默认」回落。
///
/// 为什么要有标记回落：用户手动选了 `-legacy` 轨，之后自动更新必须继续用
/// `-legacy`。回落到默认轨会把老内核上的 ffmpeg 换成一个跑不起来的新构建。
pub fn resolve_asset(
    requested_platform: Option<&str>,
    requested_variant: Option<&str>,
    marker: Option<&BuildMarker>,
) -> Result<AssetSpec, ReleaseError> {
    let avail = available_platforms().ok_or_else(|| ReleaseError::UnsupportedPlatform {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })?;
    let (_, ext) = build_platform().ok_or_else(|| ReleaseError::UnsupportedPlatform {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })?;

    let platform = match requested_platform {
        Some(p) if avail.contains(&p) => p.to_string(),
        Some(p) => return Err(ReleaseError::BadTarget(format!("平台轨 {p}"))),
        None => marker
            .map(|m| m.platform.as_str())
            .filter(|p| avail.contains(p))
            .map(str::to_string)
            .unwrap_or_else(|| avail[0].to_string()),
    };
    let variant = match requested_variant {
        Some(v) if VARIANT_SUFFIXES.contains(&v) => v.to_string(),
        Some(v) => return Err(ReleaseError::BadTarget(format!("构建变体 {v}"))),
        None => marker
            .map(|m| m.variant.as_str())
            .filter(|v| VARIANT_SUFFIXES.contains(v))
            .map(str::to_string)
            .unwrap_or_else(|| VARIANT_SUFFIXES[0].to_string()),
    };
    Ok(AssetSpec {
        platform,
        variant,
        ext,
    })
}

/// `tools/ffmpeg-build.json` 内容：标记该 tools 副本由本程序下载维护。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMarker {
    /// 已安装压缩包的 sha256（与远端 `.sha256` 比对判断是否有更新）。
    pub archive_sha256: String,
    /// 下载时使用的平台轨。
    pub platform: String,
    /// 下载时使用的变体后缀（旧标记无此字段，按静态处理）。
    #[serde(default)]
    pub variant: String,
    /// 本次换入 `tools/` 的文件名清单（旧标记无此字段，按三件套处理）。
    ///
    /// 换轨/换形态时用它清掉上一版遗留的旁位库（`-shared` 变体会带一堆 `.so`）。
    #[serde(default)]
    pub files: Vec<String>,
    /// `ffmpeg -version` 首行。
    pub version: String,
    /// 安装完成时间（RFC 3339）。
    pub installed_at: String,
}

impl BuildMarker {
    pub fn new(
        archive_sha256: impl Into<String>,
        spec: &AssetSpec,
        version: impl Into<String>,
    ) -> Self {
        Self {
            archive_sha256: archive_sha256.into(),
            platform: spec.platform.clone(),
            variant: spec.variant.clone(),
            files: MANAGED_BINARIES.iter().map(|s| s.to_string()).collect(),
            version: version.into(),
            installed_at: String::new(),
        }
    }

    /// 受管文件清单（空则回落到三件套）。
    pub fn managed_files(&self) -> Vec<String> {
        if self.files.is_empty() {
            MANAGED_BINARIES.iter().map(|s| s.to_string()).collect()
        } else {
            self.files.clone()
        }
    }

    /// 与远端 sha256 比对：不同即需要更新。
    pub fn needs_update(&self, remote_sha256: &str) -> bool {
        !self
            .archive_sha256
            .eq_ignore_ascii_case(remote_sha256.trim())
    }
}

/// 读安装标记；缺失或解析失败都返回 `None`（视为「非本程序安装」）。
///
/// **解析失败也当没有**：手改坏的标记如果被当成「有标记」，自动更新会去替换
/// 一个可能是用户手动放的副本。
pub fn read_marker(tools_dir: &Path) -> Option<BuildMarker> {
    let text = fs::read_to_string(tools_dir.join(MARKER_FILE_NAME)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 写安装标记（先写 tmp 再 rename）。
pub fn write_marker(tools_dir: &Path, marker: &BuildMarker) -> Result<(), ReleaseError> {
    fs::create_dir_all(tools_dir).map_err(|e| io_err(tools_dir, e))?;
    let target = tools_dir.join(MARKER_FILE_NAME);
    let tmp = tools_dir.join(format!("{MARKER_FILE_NAME}.{}.tmp", next_seq()));
    let text = serde_json::to_string_pretty(marker).map_err(|e| ReleaseError::Io {
        path: target.display().to_string(),
        detail: e.to_string(),
    })?;
    fs::write(&tmp, text).map_err(|e| io_err(&tmp, e))?;
    fs::rename(&tmp, &target).map_err(|e| io_err(&target, e))?;
    Ok(())
}

/// 解析 sha256sum 格式的校验文件（`<hex>  <name>`）。
///
/// 也接受只有一串 hex 的文件：部分镜像会把 `.sha256` 简化成裸摘要。
pub fn parse_sha256_file(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let first = line.split_whitespace().next()?;
        if first.len() == 64 && first.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(first.to_ascii_lowercase());
        }
    }
    None
}

/// 从上游单一 `checksums.sha256` 里提取**指定资产**的摘要。
///
/// 支持 `sha256sum` 格式（`<hex>  <name>` / `<hex> *<name>`）、BSD 格式
/// （`SHA256 (<name>) = <hex>`）、以及只有裸 hex 的旧式单文件。  
/// 文件有具名条目但找不到目标资产时返回 `None`（绝不回落到第一条别的资产）。
pub fn parse_checksum_for_asset(text: &str, asset: &str) -> Option<String> {
    let mut bare: Option<String> = None;
    let mut saw_named = false;
    let asset_bare = asset.rsplit(['/', '\\']).next().unwrap_or(asset);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // BSD 格式：SHA256 (name) = hash
        if let Some(rest) = line.strip_prefix("SHA256 (") {
            if let Some((name, hash_part)) = rest.split_once(") = ") {
                saw_named = true;
                let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
                if name == asset_bare {
                    let h = hash_part.trim().to_ascii_lowercase();
                    if h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Some(h);
                    }
                }
                continue;
            }
        }
        let mut parts = line.split_whitespace();
        let first = parts.next().unwrap_or("");
        if first.len() == 64 && first.chars().all(|c| c.is_ascii_hexdigit()) {
            match parts.next() {
                None => {
                    bare = Some(first.to_ascii_lowercase());
                }
                Some(name) => {
                    saw_named = true;
                    let name = name.trim_start_matches('*');
                    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
                    if name == asset_bare {
                        return Some(first.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    if saw_named {
        None
    } else {
        bare
    }
}

/// 计算文件 sha256（流式，不整文件读进内存）。
pub fn sha256_file(path: &Path) -> Result<String, ReleaseError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut f = fs::File::open(path).map_err(|e| io_err(path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| io_err(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// 字节 → 小写 hex。
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// 分段下载计划：把 `total` 切成不超过 [`PARALLEL_PARTS`] 段。
///
/// 小于 [`PARALLEL_MIN_BYTES`] 或 `total==0`（服务端没给 Content-Length）时
/// 返回单段 —— 不知道总长就没法切。
pub fn plan_parts(total: u64) -> Vec<(u64, u64)> {
    if total < PARALLEL_MIN_BYTES {
        return vec![(0, total.saturating_sub(1))];
    }
    let parts = PARALLEL_PARTS.min(total / PARALLEL_MIN_BYTES).max(1);
    let chunk = total.div_ceil(parts);
    let mut out = Vec::with_capacity(parts as usize);
    let mut start = 0u64;
    while start < total {
        let end = (start + chunk - 1).min(total - 1);
        out.push((start, end));
        start = end + 1;
    }
    out
}

/// 代理 URL 是否应该用于社区下载。
///
/// **localhost 不代理**：用户配了 `127.0.0.1:7890` 的本地代理，如果镜像地址
/// 本身也是本地（自建镜像），走代理会绕回自己形成环。
pub fn community_proxy_url(proxy: Option<&str>, target: &str) -> Option<String> {
    let proxy = proxy?.trim();
    if proxy.is_empty() {
        return None;
    }
    if is_local_target(target) {
        return None;
    }
    Some(proxy.to_string())
}

/// 目标 URL 是否指向本机。
pub fn is_local_target(url: &str) -> bool {
    let authority = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    // 去掉 userinfo。
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    // **IPv6 字面量带方括号且自身含 `:`**（`[::1]:8080`），不能直接按 `:` 切。
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "::1" | "0.0.0.0") || is_loopback_v4(host)
}

/// 是否 `127.0.0.0/8` 的 IPv4 字面量。
///
/// **不能只判 `starts_with("127.")`**：`127.example.com` 是个合法域名，被判成本机
/// 会让本该走代理的下载绕回自己。
fn is_loopback_v4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 || parts[0] != "127" {
        return false;
    }
    parts[1..]
        .iter()
        .all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()))
}

/// 临时下载路径：`{tools}/{name}.{pid}.{seq}.part`。
pub fn part_path(tools_dir: &Path, name: &str) -> PathBuf {
    tools_dir.join(format!("{name}.{}.{}.part", std::process::id(), next_seq()))
}

fn next_seq() -> u64 {
    TMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 替换计划：解包后的暂存目录、目标目录、备份目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    /// 解包出来的新二进制所在目录（`tools/.staging-<seq>`）。
    pub staged: PathBuf,
    /// 最终目标目录（`tools/`）。
    pub target: PathBuf,
    /// 旧版本备份目录（`tools.old`），冒烟失败时换回来。
    pub backup: PathBuf,
}

impl InstallPlan {
    pub fn new(tools_dir: &Path) -> Self {
        let parent = tools_dir.parent().unwrap_or(tools_dir);
        let base = tools_dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "tools".to_string());
        Self {
            staged: parent.join(format!(".{base}-staging-{}", next_seq())),
            target: tools_dir.to_path_buf(),
            backup: parent.join(format!("{base}.old")),
        }
    }
}

/// 一次安装的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// 实际下载的字节数。
    pub bytes: u64,
    /// 校验通过的摘要。
    pub sha256: String,
    /// 换入的文件名清单。
    pub files: Vec<String>,
    /// `ffmpeg -version` 首行。
    pub version: String,
}

/// 下载抽象：由装配层注入（通常是 `vigilrec-net` 的客户端）。
///
/// 用 trait 而不是直接依赖 `net`：依赖方向 `media-ffmpeg → config`，
/// 横向依赖 `net` 会在 `net` 需要 ffmpeg 工具路径时成环。
#[allow(async_fn_in_trait)]
pub trait Downloader: Send + Sync {
    /// 下载 `url` 到 `dest`，返回字节数。
    async fn fetch(&self, url: &str, dest: &Path) -> Result<u64, ReleaseError>;

    /// 下载 `url` 并返回文本（用于 `.sha256`）。
    async fn fetch_text(&self, url: &str) -> Result<String, ReleaseError>;
}

/// 串行执行一段安装动作（进程内全局锁）。
///
/// 锁是 `parking_lot::Mutex`，**不要跨 await 持有**：调用方在拿锁之前把下载
/// 做完（下载慢且不需要串行），只在「替换文件 + 写标记」这段短临界区持锁。
pub fn with_install_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = INSTALL_LOCK.lock();
    f()
}

/// 等待 ffmpeg 空闲。
///
/// `is_busy` 由调用方注入（`vigilrec_media_ffmpeg::proc::is_idle` 取反），
/// 便于测试时不真的去拉进程。
pub fn wait_until_idle(
    is_busy: &dyn Fn() -> bool,
    max_wait: Duration,
    poll: Duration,
    sleep: &dyn Fn(Duration),
) -> Result<(), ReleaseError> {
    let started = vigilrec_config::clock::mono();
    loop {
        if !is_busy() {
            return Ok(());
        }
        if started.elapsed() >= max_wait {
            return Err(ReleaseError::StillBusy {
                waited_secs: started.elapsed().as_secs(),
            });
        }
        sleep(poll);
    }
}

/// 冒烟检查：跑 `<exe> -version`，首行非空才算成功。
///
/// 不看退出码就够了吗？不够——静态构建在缺 glibc 符号时可能返回 1 并打印
/// 一段错误；而某些打包错误的二进制会返回 0 但什么都不打印。所以两个条件
/// 都要满足。
pub fn smoke_check(exe: &Path) -> Result<String, ReleaseError> {
    use crate::proc::NoWindowExt;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(exe);
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .no_window();
    let out = cmd
        .output()
        .map_err(|e| ReleaseError::Smoke(format!("{} 无法执行：{e}", exe.display())))?;
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !out.status.success() {
        let tail: String = String::from_utf8_lossy(&out.stderr)
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(ReleaseError::Smoke(format!(
            "退出码 {:?}：{tail}",
            out.status.code()
        )));
    }
    if first.is_empty() {
        return Err(ReleaseError::Smoke("没有输出版本信息".to_string()));
    }
    Ok(first)
}

/// 换入新文件：旧文件先挪进 `backup`，新文件 rename 到 `target`。
///
/// 顺序：**先备份再替换**。反过来在 rename 失败时旧文件已经没了，用户手上
/// 一份 ffmpeg 都不剩。
pub fn swap_files(plan: &InstallPlan, files: &[String]) -> Result<(), ReleaseError> {
    fs::create_dir_all(&plan.backup).map_err(|e| io_err(&plan.backup, e))?;
    fs::create_dir_all(&plan.target).map_err(|e| io_err(&plan.target, e))?;
    for name in files {
        let from = plan.staged.join(name);
        if !from.exists() {
            continue;
        }
        let to = plan.target.join(name);
        if to.exists() {
            let bak = plan.backup.join(name);
            // 旧备份可能还在（上次回滚失败），先删。
            let _ = fs::remove_file(&bak);
            fs::rename(&to, &bak).map_err(|e| io_err(&to, e))?;
        }
        fs::rename(&from, &to).map_err(|e| io_err(&to, e))?;
        set_executable(&to)?;
    }
    Ok(())
}

/// 回滚：把 `backup` 里的文件换回 `target`。
pub fn rollback(plan: &InstallPlan, files: &[String]) -> Result<(), ReleaseError> {
    for name in files {
        let bak = plan.backup.join(name);
        if !bak.exists() {
            continue;
        }
        let to = plan.target.join(name);
        let _ = fs::remove_file(&to);
        fs::rename(&bak, &to).map_err(|e| io_err(&to, e))?;
    }
    Ok(())
}

/// 清掉上一版遗留的受管文件（换轨/换形态时旁位库要一起清）。
///
/// `previous` 与 `current` 的差集就是要删的。**只删清单内的名字**：`tools/`
/// 里可能有用户自己放的脚本，按「不在新清单里就删」会误删。
pub fn purge_stale(plan: &InstallPlan, previous: &[String], current: &[String]) -> Vec<String> {
    let keep: BTreeMap<&str, ()> = current.iter().map(|s| (s.as_str(), ())).collect();
    let mut removed = Vec::new();
    for name in previous {
        if keep.contains_key(name.as_str()) {
            continue;
        }
        let path = plan.target.join(name);
        if fs::remove_file(&path).is_ok() {
            removed.push(name.clone());
        }
    }
    removed
}

/// 设置可执行位（Unix `0o755`；其它平台空操作）。
pub fn set_executable(path: &Path) -> Result<(), ReleaseError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = fs::metadata(path)
            .map_err(|e| io_err(path, e))?
            .permissions();
        perm.set_mode(0o755);
        fs::set_permissions(path, perm).map_err(|e| io_err(path, e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 解包命令（7z / tar）。
///
/// 返回 `(program, args)`；调用方负责 `no_window()` 与超时。
pub fn extract_command(archive: &Path, dest: &Path) -> Option<(String, Vec<String>)> {
    let name = archive.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".7z") {
        Some((
            "7z".to_string(),
            vec![
                "x".to_string(),
                "-y".to_string(),
                format!("-o{}", dest.display()),
                archive.display().to_string(),
            ],
        ))
    } else if name.ends_with(".tar.xz") || name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some((
            "tar".to_string(),
            vec![
                "-xf".to_string(),
                archive.display().to_string(),
                "-C".to_string(),
                dest.display().to_string(),
            ],
        ))
    } else {
        None
    }
}

/// 在解包目录里找二进制（FFmpeg-Builds 会多套一层 `ffmpeg-latest-*/bin/`）。
///
/// 返回 `(名字, 路径)` 列表，只收 [`MANAGED_BINARIES`] 里存在的。
pub fn locate_binaries(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            // **必须比对完整文件名**：`ffmpeg.c` 的 `file_stem()` 是 `ffmpeg`，
            // 用 stem 判会把源码/头文件当成可执行文件收进来。
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let bare = name
                .strip_suffix(".exe")
                .or_else(|| name.strip_suffix(".EXE"))
                .unwrap_or(&name)
                .to_string();
            if MANAGED_BINARIES.contains(&bare.as_str()) && name != format!("{bare}.c") {
                out.push((bare, path));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn platform_pairs_match_upstream_assets() {
        assert_eq!(platform_pair("windows", "x86_64"), Some(("win64", "zip")));
        assert_eq!(
            platform_pair("windows", "aarch64"),
            Some(("winarm64", "zip"))
        );
        assert_eq!(
            platform_pair("linux", "x86_64"),
            Some(("linux64", "tar.xz"))
        );
        assert_eq!(
            platform_pair("linux", "aarch64"),
            Some(("linuxarm64", "tar.xz"))
        );
        // 上游 FFmpeg-Builds 没有 macOS 产物 → 不猜。
        assert_eq!(platform_pair("macos", "aarch64"), None);
        assert_eq!(platform_pair("macos", "x86_64"), None);
        assert_eq!(platform_pair("freebsd", "x86_64"), None);
    }

    #[test]
    fn archive_names_match_upstream() {
        let spec = AssetSpec {
            platform: "linux64".to_string(),
            variant: "-gpl".to_string(),
            ext: "tar.xz",
        };
        assert_eq!(
            spec.archive_name(),
            "ffmpeg-master-latest-linux64-gpl.tar.xz"
        );
        assert_eq!(spec.checksum_name(), CHECKSUMS_NAME);

        let shared = AssetSpec {
            platform: "linuxarm64".to_string(),
            variant: "-lgpl-shared".to_string(),
            ext: "tar.xz",
        };
        assert_eq!(
            shared.archive_name(),
            "ffmpeg-master-latest-linuxarm64-lgpl-shared.tar.xz"
        );
    }

    #[test]
    fn mirror_prefix_joins_cleanly() {
        let spec = AssetSpec {
            platform: "linux64".to_string(),
            variant: "-gpl".to_string(),
            ext: "tar.xz",
        };
        assert_eq!(
            spec.archive_url(""),
            format!("{RELEASE_BASE}/ffmpeg-master-latest-linux64-gpl.tar.xz")
        );
        assert_eq!(
            spec.archive_url("https://ghproxy.example/"),
            format!(
                "https://ghproxy.example/{RELEASE_BASE}/ffmpeg-master-latest-linux64-gpl.tar.xz"
            )
        );
        // 尾部多余斜杠要被 trim 掉（前缀语义是 `<mirror>/<url>`，URL 自身的
        // `https://` 保留，所以只断言拼接处不出现 `//`）。
        assert!(spec
            .archive_url("https://m.example//")
            .starts_with("https://m.example/https://github.com/"));
        assert_eq!(
            spec.checksum_url(""),
            format!("{RELEASE_BASE}/{CHECKSUMS_NAME}")
        );
    }

    #[test]
    fn explicit_targets_are_whitelisted() {
        // 用当前宿主能支持的轨，跨平台测试机跑不了就跳过断言。
        if available_platforms().is_none() {
            return;
        }
        let default = available_platforms().unwrap()[0];
        let spec = resolve_asset(Some(default), Some("-gpl-shared"), None).unwrap();
        assert_eq!(spec.variant, "-gpl-shared");
        // 缺省变体默认 gpl 静态。
        let spec = resolve_asset(Some(default), None, None).unwrap();
        assert_eq!(spec.variant, "-gpl");
        // 非法轨/变体要报错而不是静默回落。
        assert!(matches!(
            resolve_asset(Some("plan9-x86_64"), None, None),
            Err(ReleaseError::BadTarget(_))
        ));
        assert!(matches!(
            resolve_asset(None, Some("-fat"), None),
            Err(ReleaseError::BadTarget(_))
        ));
    }

    #[test]
    fn marker_keeps_previous_track() {
        if available_platforms().is_none() {
            return;
        }
        let avail = available_platforms().unwrap();
        // 构造一个「上次装在 gpl-shared 变体」的标记。
        let marker = BuildMarker {
            archive_sha256: "a".repeat(64),
            platform: avail.last().unwrap().to_string(),
            variant: "-gpl-shared".to_string(),
            files: vec!["ffmpeg".to_string()],
            version: "ffmpeg version 7.0".to_string(),
            installed_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let spec = resolve_asset(None, None, Some(&marker)).unwrap();
        assert_eq!(spec.platform, *avail.last().unwrap());
        assert_eq!(spec.variant, "-gpl-shared");
    }

    #[test]
    fn marker_needs_update_compares_hex_case_insensitively() {
        let spec = AssetSpec {
            platform: "linux64".to_string(),
            variant: "-gpl".to_string(),
            ext: "tar.xz",
        };
        let m = BuildMarker::new("abc123", &spec, "ffmpeg version 7.0");
        assert!(!m.needs_update("ABC123"));
        assert!(!m.needs_update("  abc123  "));
        assert!(m.needs_update("def456"));
    }

    #[test]
    fn marker_roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let spec = AssetSpec {
            platform: "linux64".to_string(),
            variant: "-gpl".to_string(),
            ext: "tar.xz",
        };
        let m = BuildMarker::new("d".repeat(64), &spec, "ffmpeg version 7.0");
        write_marker(dir.path(), &m).unwrap();
        let back = read_marker(dir.path()).unwrap();
        assert_eq!(back, m);
        // 旧标记没有 files 字段 → 回落到三件套。
        let old = BuildMarker {
            files: Vec::new(),
            ..m.clone()
        };
        assert_eq!(old.managed_files(), MANAGED_BINARIES);
    }

    #[test]
    fn broken_marker_is_treated_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(MARKER_FILE_NAME), "{ not json").unwrap();
        assert!(read_marker(dir.path()).is_none());
        // 文件不存在也一样。
        assert!(read_marker(&dir.path().join("nope")).is_none());
    }

    #[test]
    fn checksum_parsing_accepts_both_shapes() {
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(
            parse_sha256_file(&format!("{hex}  ffmpeg-master-latest-linux64-gpl.tar.xz\n")),
            Some(hex.to_string())
        );
        assert_eq!(parse_sha256_file(hex), Some(hex.to_string()));
        assert_eq!(
            parse_sha256_file(&hex.to_uppercase()),
            Some(hex.to_string())
        );
        // 注释与空行跳过。
        assert_eq!(
            parse_sha256_file(&format!("# comment\n\n{hex}  a.tar.xz")),
            Some(hex.to_string())
        );
        // 长度不对 / 非 hex → None。
        assert_eq!(parse_sha256_file("deadbeef  a.tar.xz"), None);
        assert_eq!(parse_sha256_file(""), None);
        assert_eq!(parse_sha256_file("zz".repeat(32).as_str()), None);
    }

    #[test]
    fn checksum_for_asset_picks_matching_entry_only() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let text = format!(
            "# checksums\n{a}  ffmpeg-master-latest-linux64-gpl.tar.xz\n{b} *ffmpeg-master-latest-win64-gpl.zip\n"
        );
        assert_eq!(
            parse_checksum_for_asset(&text, "ffmpeg-master-latest-linux64-gpl.tar.xz"),
            Some(a.clone())
        );
        assert_eq!(
            parse_checksum_for_asset(&text, "ffmpeg-master-latest-win64-gpl.zip"),
            Some(b.clone())
        );
        // 未列出的资产不能回落成第一条。
        assert_eq!(
            parse_checksum_for_asset(&text, "ffmpeg-master-latest-linuxarm64-gpl.tar.xz"),
            None
        );
        // BSD 风格。
        let bsd = format!("SHA256 (ffmpeg-master-latest-linux64-gpl.tar.xz) = {a}\n");
        assert_eq!(
            parse_checksum_for_asset(&bsd, "ffmpeg-master-latest-linux64-gpl.tar.xz"),
            Some(a)
        );
        // 裸摘要文件仍接受。
        assert_eq!(parse_checksum_for_asset(&b, "anything"), Some(b));
    }

    #[test]
    fn sha256_matches_known_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let abc = dir.path().join("abc");
        fs::write(&abc, b"abc").unwrap();
        assert_eq!(
            sha256_file(&abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hex_encoding_is_lowercase_padded() {
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn small_archives_are_single_part() {
        assert_eq!(plan_parts(0), vec![(0, 0)]);
        assert_eq!(plan_parts(1), vec![(0, 0)]);
        assert_eq!(
            plan_parts(PARALLEL_MIN_BYTES - 1),
            vec![(0, PARALLEL_MIN_BYTES - 2)]
        );
    }

    #[test]
    fn large_archives_split_without_gaps_or_overlaps() {
        let total = 100 * 1024 * 1024u64;
        let parts = plan_parts(total);
        assert!(parts.len() as u64 <= PARALLEL_PARTS);
        assert_eq!(parts.first().unwrap().0, 0);
        assert_eq!(parts.last().unwrap().1, total - 1);
        for w in parts.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0, "段之间不能有缝也不能重叠");
        }
        // 总覆盖必须等于 total。
        let covered: u64 = parts.iter().map(|(a, b)| b - a + 1).sum();
        assert_eq!(covered, total);
    }

    #[test]
    fn localhost_never_uses_proxy() {
        assert_eq!(
            community_proxy_url(Some("http://127.0.0.1:7890"), "http://127.0.0.1:9000/x"),
            None
        );
        assert_eq!(
            community_proxy_url(Some("http://127.0.0.1:7890"), "http://localhost/x"),
            None
        );
        assert_eq!(
            community_proxy_url(Some("http://127.0.0.1:7890"), "https://ghproxy.example/x"),
            Some("http://127.0.0.1:7890".to_string())
        );
        // 没配代理 / 空串 → None。
        assert_eq!(community_proxy_url(None, "https://x"), None);
        assert_eq!(community_proxy_url(Some("   "), "https://x"), None);
    }

    #[test]
    fn local_target_detection() {
        assert!(is_local_target("http://localhost:8080/a"));
        assert!(is_local_target("http://127.0.0.1/a"));
        assert!(is_local_target("http://127.5.5.5/a"));
        assert!(is_local_target("http://[::1]/a"));
        // 带 userinfo 也要能认出主机名。
        assert!(is_local_target("http://u:p@127.0.0.1:9/a"));
        assert!(!is_local_target("https://github.com/x"));
        assert!(!is_local_target("https://127.example.com/x"));
    }

    #[test]
    fn wait_until_idle_polls_then_gives_up() {
        // 一直忙 → 超时报错。
        let err = wait_until_idle(
            &|| true,
            Duration::from_millis(30),
            Duration::from_millis(10),
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(err, ReleaseError::StillBusy { .. }));
        // 第二次检查就空闲 → 通过。
        let n = std::sync::atomic::AtomicUsize::new(0);
        wait_until_idle(
            &|| n.fetch_add(1, Ordering::SeqCst) == 0,
            Duration::from_millis(100),
            Duration::from_millis(1),
            &|_| {},
        )
        .unwrap();
    }

    #[test]
    fn smoke_check_reports_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let err = smoke_check(&dir.path().join("nope")).unwrap_err();
        assert_eq!(err.code(), "ffmpeg.smoke_failed");
    }

    #[test]
    fn swap_and_rollback_roundtrip() {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let plan = InstallPlan::new(&tools);
        fs::create_dir_all(&plan.staged).unwrap();
        fs::create_dir_all(&tools).unwrap();
        // 旧版本在位。
        fs::write(tools.join("ffmpeg"), b"old").unwrap();
        // 新版本在暂存区。
        fs::write(plan.staged.join("ffmpeg"), b"new").unwrap();

        swap_files(&plan, &["ffmpeg".to_string()]).unwrap();
        assert_eq!(fs::read(tools.join("ffmpeg")).unwrap(), b"new");
        assert_eq!(fs::read(plan.backup.join("ffmpeg")).unwrap(), b"old");

        rollback(&plan, &["ffmpeg".to_string()]).unwrap();
        assert_eq!(fs::read(tools.join("ffmpeg")).unwrap(), b"old");
    }

    #[test]
    fn swap_skips_missing_staged_files() {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let plan = InstallPlan::new(&tools);
        fs::create_dir_all(&plan.staged).unwrap();
        // 暂存区没有 ffprobe，不该报错也不该删目标里的旧 ffprobe。
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("ffprobe"), b"keep").unwrap();
        swap_files(&plan, &["ffprobe".to_string()]).unwrap();
        assert_eq!(fs::read(tools.join("ffprobe")).unwrap(), b"keep");
    }

    #[test]
    fn purge_only_removes_files_from_previous_list() {
        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools");
        let plan = InstallPlan::new(&tools);
        fs::create_dir_all(&tools).unwrap();
        fs::write(tools.join("libavcodec.so"), b"x").unwrap();
        fs::write(tools.join("ffmpeg"), b"x").unwrap();
        // 用户自己放的脚本：不在 previous 清单里，必须留着。
        fs::write(tools.join("my-script.sh"), b"x").unwrap();

        let removed = purge_stale(
            &plan,
            &["ffmpeg".to_string(), "libavcodec.so".to_string()],
            &["ffmpeg".to_string()],
        );
        assert_eq!(removed, vec!["libavcodec.so".to_string()]);
        assert!(!tools.join("libavcodec.so").exists());
        assert!(tools.join("ffmpeg").exists());
        assert!(tools.join("my-script.sh").exists(), "用户文件不该被删");
    }

    #[test]
    fn install_plan_puts_backup_beside_target() {
        let plan = InstallPlan::new(Path::new("/opt/vigilrec/tools"));
        assert_eq!(plan.target, PathBuf::from("/opt/vigilrec/tools"));
        assert_eq!(plan.backup, PathBuf::from("/opt/vigilrec/tools.old"));
        assert!(plan
            .staged
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".tools-staging-"));
    }

    #[test]
    fn extract_command_matches_archive_kind() {
        let (prog, args) = extract_command(Path::new("a.tar.xz"), Path::new("/tmp/out")).unwrap();
        assert_eq!(prog, "tar");
        assert!(args.contains(&"-xf".to_string()));
        let (prog, _) = extract_command(Path::new("a.7z"), Path::new("/tmp/out")).unwrap();
        assert_eq!(prog, "7z");
        assert!(extract_command(Path::new("a.zip"), Path::new("/tmp")).is_none());
    }

    #[test]
    fn locate_binaries_finds_nested_layout() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("ffmpeg-latest-linux-x86_64").join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("ffmpeg"), b"x").unwrap();
        fs::write(bin.join("ffprobe"), b"x").unwrap();
        // 顶层也放一个（某些打包会平铺）。
        fs::write(dir.path().join("ffplay"), b"x").unwrap();
        // 无关文件不该被收。
        fs::write(bin.join("ffmpeg.c"), b"x").unwrap();

        let found = locate_binaries(dir.path());
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["ffmpeg", "ffplay", "ffprobe"]);
    }

    #[test]
    fn install_lock_is_reentrant_free_but_serialises() {
        // 锁本身只验证「能拿到、能放」；并发语义由 parking_lot 保证。
        let a = with_install_lock(|| 1);
        let b = with_install_lock(|| 2);
        assert_eq!((a, b), (1, 2));
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            ReleaseError::UnsupportedPlatform {
                os: "x".into(),
                arch: "y".into()
            }
            .code(),
            "ffmpeg.unsupported_platform"
        );
        assert_eq!(
            ReleaseError::HashMismatch {
                expected: "a".into(),
                actual: "b".into()
            }
            .code(),
            "ffmpeg.hash_mismatch"
        );
        assert_eq!(
            ReleaseError::MissingChecksum("x".into()).code(),
            "ffmpeg.missing_checksum"
        );
        assert_eq!(
            ReleaseError::Download("x".into()).code(),
            "ffmpeg.download_failed"
        );
        assert_eq!(
            ReleaseError::Extract("x".into()).code(),
            "ffmpeg.extract_failed"
        );
        assert_eq!(
            ReleaseError::BadTarget("x".into()).code(),
            "ffmpeg.bad_target"
        );
        assert_eq!(
            ReleaseError::Io {
                path: "p".into(),
                detail: "d".into()
            }
            .code(),
            "ffmpeg.io_failed"
        );
        assert_eq!(
            ReleaseError::StillBusy { waited_secs: 1 }.code(),
            "ffmpeg.still_busy"
        );
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(VARIANT_SUFFIXES.len(), 4);
        assert_eq!(PARALLEL_PARTS, 8);
        assert_eq!(PARALLEL_MIN_BYTES, 4 * 1024 * 1024);
        assert_eq!(IDLE_POLL_INTERVAL, Duration::from_secs(30));
        assert_eq!(MANAGED_BINARIES.len(), 3);
        // 冒烟超时必须远小于解包超时（冒烟只跑 -version）。
        assert!(SMOKE_TIMEOUT < EXTRACT_TIMEOUT);
    }
}
