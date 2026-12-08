//! 社区模块分发 / 安装（`docs/2-分层设计/14-L5后处理层.md` §10.2b，台账 P-10）。
//!
//! # 分工
//!
//! **拉清单在前端，后端只管安全落地文件**——这是 §10.2b 的原话，也是本模块
//! 的边界。后端不认识「模块市场」这个概念，只接受一条
//! [`RegistryModule`] 记录 + 当前平台标识，把它安全地变成一个可执行文件。
//!
//! # 三件必须做对的事
//!
//! 1. **sha256 校验**：模块是**会以当前用户身份执行的二进制**，装错等于把机器
//!    交出去。清单里给了哈希就必须逐字节比对，不符立刻失败并删临时文件。
//!    清单没给哈希时只告警放行——这是 §10.2b 的明确选择（社区早期模块普遍
//!    没填），但我们至少把「本次安装未经校验」写进日志，事后能追溯。
//! 2. **先落 `.tmp` 再 rename**：直接写目标名会在下载中断时留下一个「看起来
//!    装好了」的半截可执行文件，下次 `--describe` 直接段错误。rename 在同一
//!    文件系统内是原子的，跨设备会失败——模块目录与临时文件都在 `modules/`
//!    下，天然同盘。
//! 3. **先删旧版再 rename**：不删的话 `{id}-{platform}-{old}` 与 `{new}` 并存，
//!    而 [`crate::module::dedupe_by_version`] 按版本取高版本，旧文件成了永不
//!    被调用的死重量；更糟的是用户看到两个版本会以为装重了。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::module::{compare_versions, name_from_filename, ModuleInfo};

/// 连接超时（§10.2b 三分超时之一）。
pub const CONNECT_TIMEOUT_SECS: u64 = 30;
/// chunk 间隔超时（读到一半卡死要能断开）。
pub const READ_TIMEOUT_SECS: u64 = 60;
/// 整体兜底超时（大文件 + 慢镜像）。
pub const TOTAL_TIMEOUT_SECS: u64 = 600;
/// 安装临时文件后缀。
pub const INSTALL_TMP_SUFFIX: &str = ".tmp";

/// 下载进度回调的采样步长（字节）。
///
/// 每 256 KiB 回调一次：模块通常几 MB，256 KiB 意味着 10~40 次回调，
/// 前端进度条够平滑；再细会让回调本身成为开销。
pub const PROGRESS_STEP_BYTES: u64 = 256 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 当前平台标识（§10.2b 六种）。
///
/// 编译期确定，不做运行时探测：用户下载的是已经编好的二进制，平台标识必须
/// 与「谁编的」一致。运行时探测在 Rosetta / qemu 下会给出与实际产物不符的值。
pub fn current_platform() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x86_64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        "unsupported"
    }
}

/// 可执行文件扩展名（Windows 带点，其它为空）。
pub fn platform_exe_ext() -> &'static str {
    if cfg!(target_os = "windows") {
        ".exe"
    } else {
        ""
    }
}

/// 清单里的一条模块记录（§10.2b）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RegistryModule {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub latest_version: String,
    /// 平台 → 下载地址。
    #[serde(default)]
    pub downloads: BTreeMap<String, String>,
    /// 平台 → sha256（小写 hex）。
    #[serde(default)]
    pub sha256: BTreeMap<String, String>,
    #[serde(default)]
    pub repo: String,
}

/// 安装错误。
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("模块 id 非法：{0}")]
    BadId(String),
    #[error("清单里没有 {platform} 平台的下载地址（模块 {id}）")]
    NoDownload { id: String, platform: String },
    #[error("下载失败：{0}")]
    Download(String),
    #[error("sha256 校验失败（模块 {id}）：期望 {expected}，实得 {actual}")]
    HashMismatch {
        id: String,
        expected: String,
        actual: String,
    },
    #[error("文件操作失败（{path}）：{detail}")]
    Io { path: String, detail: String },
    #[error("下载为空（模块 {id}）")]
    EmptyDownload { id: String },
}

/// 安装结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// 最终可执行文件路径。
    pub path: PathBuf,
    /// 实际写入字节数。
    pub bytes: u64,
    /// 是否做过 sha256 校验（清单缺哈希时为 false）。
    pub verified: bool,
    /// 被删掉的旧版本路径。
    pub removed: Vec<PathBuf>,
}

/// 版本段是否形如版本号（点号分隔的纯数字段）。
///
/// `modules/` 是用户可见目录，往里丢个 `readme.txt` 很常见；只靠「stem 里
/// 有两个 `-`」会把 `not-a-module.txt` 当成模块列出来（实测 id 会被解成
/// `not`）。版本段必须像版本号才认。
pub fn looks_like_version(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    raw.split('.')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// 校验模块 id 是否可安全用作文件名。
///
/// 只放行 `[A-Za-z0-9_-]`：模块 id 会直接拼进文件名，`../x` 之类的值能让
/// 安装写到 `modules/` 外面去。清单来自网络，必须当不可信数据处理。
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 镜像前缀拼接（§10.2b `apply_mirror`）。
///
/// mirror 为空直接返回原 URL。**不做 URL 合法性校验**：镜像配置写错时让下载
/// 自然失败并报出完整 URL，比在配置加载期静默忽略更难排查。
pub fn apply_mirror(url: &str, mirror: &str) -> String {
    let m = mirror.trim().trim_end_matches('/');
    if m.is_empty() {
        return url.to_string();
    }
    format!("{m}/{url}")
}

/// 取当前平台的下载地址。
pub fn download_url_for<'a>(module: &'a RegistryModule, platform: &str) -> Option<&'a str> {
    module
        .downloads
        .get(platform)
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
}

/// 取当前平台的期望哈希（小写 hex，去空白）。
pub fn expected_hash_for(module: &RegistryModule, platform: &str) -> Option<String> {
    module
        .sha256
        .get(platform)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// 目标文件名：`{id}-{platform}-{version}{ext}`。
///
/// 与 [`crate::module::name_from_filename`] 互逆——那个函数靠「先剥版本、再按
/// 已知平台段剥平台」还原 id，所以这里的版本段必须**不含 `-`**，平台段必须
/// 在 [`crate::module::KNOWN_PLATFORMS`] 里。
pub fn target_file_name(id: &str, platform: &str, version: &str) -> String {
    let v = if version.is_empty() { "0.0.0" } else { version };
    format!("{id}-{platform}-{v}{}", platform_exe_ext())
}

/// 安装临时文件路径（`{id}.tmp`，带 pid+序号防并发撞名）。
pub fn tmp_path(modules_dir: &Path, id: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    modules_dir.join(format!(
        "{id}{INSTALL_TMP_SUFFIX}.{}.{seq}",
        std::process::id()
    ))
}

/// 列出 `modules/` 下属于 `id` 的全部文件（含 `.tmp` 残留）。
///
/// 判据是**模块名精确等于 id**——用 `starts_with(id)` 会让 `cover` 的卸载
/// 顺手删掉 `cover-sprite`。
pub fn module_files(modules_dir: &Path, id: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(modules_dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| name_from_filename(p).as_deref() == Some(id))
        .collect();
    out.sort();
    out
}

/// 删掉属于 `id` 的所有既有文件（`install` 前置 + `uninstall` 主体）。
pub fn remove_module_files(modules_dir: &Path, id: &str) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for p in module_files(modules_dir, id) {
        match std::fs::remove_file(&p) {
            Ok(()) => removed.push(p),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %p.display(), error = %e, "删除旧模块文件失败");
            }
        }
    }
    removed
}

/// 卸载（幂等，找不到静默成功）。
pub fn uninstall_module(modules_dir: &Path, id: &str) -> Vec<PathBuf> {
    if !is_safe_id(id) {
        return Vec::new();
    }
    remove_module_files(modules_dir, id)
}

/// 已安装模块的版本（同 id 取最高版本），供「已装 / 可升级」判断。
pub fn installed_version(modules_dir: &Path, id: &str) -> Option<String> {
    module_files(modules_dir, id)
        .iter()
        .filter_map(|p| crate::module::version_from_filename(p))
        .filter(|v| looks_like_version(v))
        .max_by(|a, b| compare_versions(a, b))
}

/// 是否需要升级（已装版本低于清单版本）。
pub fn needs_upgrade(modules_dir: &Path, module: &RegistryModule) -> bool {
    let Some(have) = installed_version(modules_dir, &module.id) else {
        return true;
    };
    compare_versions(&have, &module.latest_version).is_lt()
}

/// Unix 设可执行位；非 Unix 空操作。
fn set_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(path)?.permissions();
        perm.set_mode(perm.mode() | 0o111);
        std::fs::set_permissions(path, perm)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 把下载好的字节落成可执行文件（同步部分，便于单测）。
///
/// 顺序铁律：**校验 → 写 tmp → 删旧 → rename → 设权限**。校验放在最前面，
/// 因为写 tmp 之后才发现哈希不符还要回删，多一次失败路径。
pub fn install_bytes(
    modules_dir: &Path,
    module: &RegistryModule,
    platform: &str,
    bytes: &[u8],
    expected: Option<&str>,
) -> Result<InstallOutcome, InstallError> {
    if !is_safe_id(&module.id) {
        return Err(InstallError::BadId(module.id.clone()));
    }
    if bytes.is_empty() {
        return Err(InstallError::EmptyDownload {
            id: module.id.clone(),
        });
    }
    let verified = match expected {
        Some(exp) => {
            let actual = sha256_hex(bytes);
            if actual != exp {
                return Err(InstallError::HashMismatch {
                    id: module.id.clone(),
                    expected: exp.to_string(),
                    actual,
                });
            }
            true
        }
        None => {
            tracing::warn!(
                module = %module.id,
                "清单未提供 sha256，本次安装未经校验"
            );
            false
        }
    };

    std::fs::create_dir_all(modules_dir).map_err(|e| InstallError::Io {
        path: modules_dir.to_string_lossy().to_string(),
        detail: e.to_string(),
    })?;

    let tmp = tmp_path(modules_dir, &module.id);
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io {
            path: tmp.to_string_lossy().to_string(),
            detail: e.to_string(),
        });
    }

    let target = modules_dir.join(target_file_name(
        &module.id,
        platform,
        &module.latest_version,
    ));
    let removed = remove_module_files(modules_dir, &module.id);
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io {
            path: target.to_string_lossy().to_string(),
            detail: e.to_string(),
        });
    }
    if let Err(e) = set_executable(&target) {
        // 权限设不上时模块装了也跑不了，但文件已就位——报错让用户看到
        return Err(InstallError::Io {
            path: target.to_string_lossy().to_string(),
            detail: format!("设置可执行位失败：{e}"),
        });
    }
    Ok(InstallOutcome {
        path: target,
        bytes: bytes.len() as u64,
        verified,
        removed,
    })
}

/// sha256 小写 hex。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// 流式下载的接收器：边收边写临时文件 + 累计 sha256 + 回调进度。
pub struct InstallSink {
    file: std::fs::File,
    hasher: Sha256,
    written: u64,
    next_report: u64,
    progress: Box<dyn FnMut(u64) + Send>,
}

impl InstallSink {
    /// 打开 `path` 作为写入目标（已存在则截断）。
    pub fn create(path: &Path, progress: Box<dyn FnMut(u64) + Send>) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Self {
            file: std::fs::File::create(path)?,
            hasher: Sha256::new(),
            written: 0,
            next_report: PROGRESS_STEP_BYTES,
            progress,
        })
    }

    /// 已写字节数。
    pub fn written(&self) -> u64 {
        self.written
    }

    /// 结束并返回 `(字节数, sha256 hex)`。
    pub fn finish(self) -> std::io::Result<(u64, String)> {
        use std::io::Write;
        let mut f = self.file;
        f.flush()?;
        // 落盘再 rename：fsync 之前断电会让 rename 成功但内容为空
        f.sync_all()?;
        Ok((self.written, hex::encode(self.hasher.finalize())))
    }
}

#[async_trait::async_trait]
impl vigilrec_net::ChunkSink for InstallSink {
    async fn chunk(&mut self, data: &[u8]) -> Result<(), vigilrec_net::NetError> {
        use std::io::Write;
        self.file
            .write_all(data)
            .map_err(|e| vigilrec_net::NetError::Request(format!("写模块文件失败：{e}")))?;
        self.hasher.update(data);
        self.written += data.len() as u64;
        if self.written >= self.next_report {
            (self.progress)(self.written);
            while self.next_report <= self.written {
                self.next_report += PROGRESS_STEP_BYTES;
            }
        }
        Ok(())
    }
}

/// 异步安装（走 `vigilrec-net::HttpClient`，复用代理分腿与限流）。
///
/// `client` 为 `None` 时用默认直连客户端——模块市场是少数「用户没配代理也该
/// 能用」的路径，但配了代理就必须走代理（国内访问 GitHub 直连常超时）。
pub async fn install_module(
    client: &dyn vigilrec_net::HttpClient,
    modules_dir: &Path,
    module: &RegistryModule,
    platform: &str,
    mirror: &str,
    progress: Box<dyn FnMut(u64) + Send + 'static>,
) -> Result<InstallOutcome, InstallError> {
    if !is_safe_id(&module.id) {
        return Err(InstallError::BadId(module.id.clone()));
    }
    let raw = download_url_for(module, platform).ok_or_else(|| InstallError::NoDownload {
        id: module.id.clone(),
        platform: platform.to_string(),
    })?;
    let url = apply_mirror(raw, mirror);
    let expected = expected_hash_for(module, platform);

    std::fs::create_dir_all(modules_dir).map_err(|e| InstallError::Io {
        path: modules_dir.to_string_lossy().to_string(),
        detail: e.to_string(),
    })?;
    let tmp = tmp_path(modules_dir, &module.id);

    let mut sink = InstallSink::create(&tmp, progress).map_err(|e| InstallError::Io {
        path: tmp.to_string_lossy().to_string(),
        detail: e.to_string(),
    })?;
    let headers: vigilrec_net::Headers = Vec::new();
    let head = client.get_stream(&url, &headers, &mut sink).await;
    let head = match head {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(InstallError::Download(e.to_string()));
        }
    };
    if !(200..300).contains(&head.status) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Download(format!(
            "HTTP {} （{url}）",
            head.status
        )));
    }
    let (bytes_written, actual) = match sink.finish() {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(InstallError::Io {
                path: tmp.to_string_lossy().to_string(),
                detail: e.to_string(),
            });
        }
    };
    if bytes_written == 0 {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::EmptyDownload {
            id: module.id.clone(),
        });
    }
    // 声明了 Content-Length 就必须收满：镜像站截断响应是最常见的「装了个坏
    // 二进制」来源，而 sha256 校验在清单缺哈希时拦不住它。
    if let Some(expect_len) = head.content_length() {
        if expect_len != bytes_written {
            let _ = std::fs::remove_file(&tmp);
            return Err(InstallError::Download(format!(
                "响应长度不符：声明 {expect_len}，实收 {bytes_written}"
            )));
        }
    }

    let verified = match expected.as_deref() {
        Some(exp) => {
            if actual != exp {
                let _ = std::fs::remove_file(&tmp);
                return Err(InstallError::HashMismatch {
                    id: module.id.clone(),
                    expected: exp.to_string(),
                    actual,
                });
            }
            true
        }
        None => {
            tracing::warn!(module = %module.id, "清单未提供 sha256，本次安装未经校验");
            false
        }
    };

    let target = modules_dir.join(target_file_name(
        &module.id,
        platform,
        &module.latest_version,
    ));
    let removed = remove_module_files(modules_dir, &module.id);
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(InstallError::Io {
            path: target.to_string_lossy().to_string(),
            detail: e.to_string(),
        });
    }
    set_executable(&target).map_err(|e| InstallError::Io {
        path: target.to_string_lossy().to_string(),
        detail: format!("设置可执行位失败：{e}"),
    })?;
    Ok(InstallOutcome {
        path: target,
        bytes: bytes_written,
        verified,
        removed,
    })
}

/// 清单解析（前端拉来的 JSON 数组）。
pub fn parse_registry(text: &str) -> Result<Vec<RegistryModule>, InstallError> {
    serde_json::from_str(text).map_err(|e| InstallError::Download(format!("清单解析失败：{e}")))
}

/// 从已装文件反推 `ModuleInfo` 之外的展示信息（不执行模块）。
pub fn describe_installed(path: &Path) -> Option<(String, String)> {
    let id = name_from_filename(path)?;
    let version = crate::module::version_from_filename(path).unwrap_or_default();
    Some((id, version))
}

/// 汇总已装模块（id → 最高版本 + 路径），供前端「已装」标记。
pub fn installed_map(modules_dir: &Path) -> BTreeMap<String, (String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(modules_dir) else {
        return BTreeMap::new();
    };
    let mut out: BTreeMap<String, (String, PathBuf)> = BTreeMap::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let p = entry.path();
        if !p.is_file() || !crate::module::has_valid_module_filename(&p) {
            continue;
        }
        let Some(id) = name_from_filename(&p) else {
            continue;
        };
        let version = crate::module::version_from_filename(&p).unwrap_or_default();
        if !looks_like_version(&version) {
            continue;
        }
        match out.get(&id) {
            Some((have, _)) if compare_versions(&version, have).is_le() => {}
            _ => {
                out.insert(id, (version, p));
            }
        }
    }
    out
}

/// 校验一条清单记录的自洽性（不联网）。
///
/// 返回问题列表，空 = 没问题。**只看能否安装**，不评价描述/许可证等内容。
pub fn validate_entry(module: &RegistryModule, platform: &str) -> Vec<String> {
    let mut issues = Vec::new();
    if !is_safe_id(&module.id) {
        issues.push(format!("id 非法：{}", module.id));
    }
    if module.latest_version.trim().is_empty() {
        issues.push("缺少 latest_version".into());
    }
    if download_url_for(module, platform).is_none() {
        issues.push(format!("没有 {platform} 平台的下载地址"));
    }
    if let Some(h) = module.sha256.get(platform) {
        let h = h.trim();
        if !h.is_empty() && (h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit())) {
            issues.push(format!("{platform} 的 sha256 格式非法"));
        }
    }
    issues
}

/// 把 `ModuleInfo` 转成清单记录（发布侧用，便于工具生成清单）。
pub fn entry_from_info(info: &ModuleInfo, platform: &str, url: &str, sha: &str) -> RegistryModule {
    let mut downloads = BTreeMap::new();
    downloads.insert(platform.to_string(), url.to_string());
    let mut sha256 = BTreeMap::new();
    sha256.insert(platform.to_string(), sha.to_string());
    RegistryModule {
        id: info.id.clone(),
        name: info.name.clone(),
        description: info.description.clone(),
        author: String::new(),
        tags: Vec::new(),
        license: String::new(),
        latest_version: info.version.clone(),
        downloads,
        sha256,
        repo: String::new(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn module(id: &str, version: &str) -> RegistryModule {
        let mut downloads = BTreeMap::new();
        downloads.insert("linux-x86_64".to_string(), "https://e/x".to_string());
        let mut sha256 = BTreeMap::new();
        sha256.insert("linux-x86_64".to_string(), sha256_hex(b"payload"));
        RegistryModule {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            author: String::new(),
            tags: Vec::new(),
            license: String::new(),
            latest_version: version.into(),
            downloads,
            sha256,
            repo: String::new(),
        }
    }

    #[test]
    fn platform_is_known() {
        assert_ne!(current_platform(), "unsupported");
    }

    #[test]
    fn mirror_prefixing() {
        assert_eq!(apply_mirror("https://a/b", ""), "https://a/b");
        assert_eq!(apply_mirror("https://a/b", "  "), "https://a/b");
        assert_eq!(
            apply_mirror("https://a/b", "https://ghproxy/"),
            "https://ghproxy/https://a/b"
        );
    }

    #[test]
    fn id_safety_rejects_traversal() {
        assert!(is_safe_id("cover"));
        assert!(is_safe_id("gen_srt"));
        assert!(is_safe_id("a-b_c"));
        assert!(!is_safe_id(""));
        assert!(!is_safe_id("../etc"));
        assert!(!is_safe_id("a/b"));
        assert!(!is_safe_id("a b"));
        assert!(!is_safe_id(&"x".repeat(65)));
    }

    #[test]
    fn target_name_matches_parser() {
        let name = target_file_name("cover", "linux-x86_64", "1.2.3");
        assert_eq!(
            name,
            format!("cover-linux-x86_64-1.2.3{}", platform_exe_ext())
        );
        let p = PathBuf::from(&name);
        assert_eq!(name_from_filename(&p).as_deref(), Some("cover"));
        assert_eq!(
            crate::module::version_from_filename(&p).as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn target_name_defaults_version() {
        assert!(target_file_name("a", "linux-x86_64", "").contains("-0.0.0"));
    }

    #[test]
    fn install_bytes_verifies_hash() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        let exp = sha256_hex(b"payload");
        let out = install_bytes(dir.path(), &m, "linux-x86_64", b"payload", Some(&exp)).unwrap();
        assert!(out.verified);
        assert_eq!(out.bytes, 7);
        assert!(out.path.is_file());
        assert_eq!(std::fs::read(&out.path).unwrap(), b"payload");
    }

    #[test]
    fn install_bytes_rejects_bad_hash() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        let err = install_bytes(
            dir.path(),
            &m,
            "linux-x86_64",
            b"payload",
            Some(&"0".repeat(64)),
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::HashMismatch { .. }));
        assert!(module_files(dir.path(), "cover").is_empty(), "不留半截文件");
    }

    #[test]
    fn install_bytes_without_hash_warns_but_installs() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        let out = install_bytes(dir.path(), &m, "linux-x86_64", b"payload", None).unwrap();
        assert!(!out.verified);
        assert!(out.path.is_file());
    }

    #[test]
    fn install_bytes_rejects_unsafe_id() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("../evil", "1.0.0");
        let err = install_bytes(dir.path(), &m, "linux-x86_64", b"x", None).unwrap_err();
        assert!(matches!(err, InstallError::BadId(_)));
    }

    #[test]
    fn install_bytes_rejects_empty_payload() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        let err = install_bytes(dir.path(), &m, "linux-x86_64", b"", None).unwrap_err();
        assert!(matches!(err, InstallError::EmptyDownload { .. }));
    }

    #[test]
    fn install_removes_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("cover-linux-x86_64-0.9.0");
        std::fs::write(&old, b"old").unwrap();
        let m = module("cover", "1.0.0");
        let out = install_bytes(dir.path(), &m, "linux-x86_64", b"payload", None).unwrap();
        assert_eq!(out.removed, vec![old.clone()]);
        assert!(!old.exists());
        assert_eq!(module_files(dir.path(), "cover"), vec![out.path]);
    }

    #[test]
    fn install_leaves_no_tmp_file() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        install_bytes(dir.path(), &m, "linux-x86_64", b"payload", None).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().contains(INSTALL_TMP_SUFFIX))
                    .unwrap_or(false)
            })
            .collect();
        assert!(leftovers.is_empty(), "临时文件必须清理：{leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn installed_file_is_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        let out = install_bytes(dir.path(), &m, "linux-x86_64", b"payload", None).unwrap();
        let mode = std::fs::metadata(&out.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[test]
    fn module_files_match_exact_id_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cover-linux-x86_64-1.0.0"), b"a").unwrap();
        std::fs::write(dir.path().join("cover-sprite-linux-x86_64-1.0.0"), b"b").unwrap();
        let files = module_files(dir.path(), "cover");
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().contains("cover-linux"));
    }

    #[test]
    fn uninstall_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let m = module("cover", "1.0.0");
        install_bytes(dir.path(), &m, "linux-x86_64", b"payload", None).unwrap();
        assert_eq!(uninstall_module(dir.path(), "cover").len(), 1);
        assert!(uninstall_module(dir.path(), "cover").is_empty());
        assert!(uninstall_module(dir.path(), "nope").is_empty());
    }

    #[test]
    fn uninstall_rejects_unsafe_id() {
        let dir = tempfile::tempdir().unwrap();
        assert!(uninstall_module(dir.path(), "../x").is_empty());
    }

    #[test]
    fn installed_version_picks_highest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cover-linux-x86_64-1.0.0"), b"a").unwrap();
        std::fs::write(dir.path().join("cover-linux-x86_64-2.1.0"), b"b").unwrap();
        assert_eq!(
            installed_version(dir.path(), "cover").as_deref(),
            Some("2.1.0")
        );
        assert_eq!(installed_version(dir.path(), "missing"), None);
    }

    #[test]
    fn needs_upgrade_compares_versions() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            needs_upgrade(dir.path(), &module("cover", "1.0.0")),
            "没装=要装"
        );
        std::fs::write(dir.path().join("cover-linux-x86_64-1.0.0"), b"a").unwrap();
        assert!(!needs_upgrade(dir.path(), &module("cover", "1.0.0")));
        assert!(needs_upgrade(dir.path(), &module("cover", "1.1.0")));
        assert!(!needs_upgrade(dir.path(), &module("cover", "0.9.0")));
    }

    #[test]
    fn installed_map_dedupes_by_highest_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cover-linux-x86_64-1.0.0"), b"a").unwrap();
        std::fs::write(dir.path().join("cover-linux-x86_64-2.0.0"), b"b").unwrap();
        std::fs::write(dir.path().join("not-a-module.txt"), b"c").unwrap();
        let map = installed_map(dir.path());
        assert_eq!(map.len(), 1);
        assert_eq!(map["cover"].0, "2.0.0");
    }

    #[test]
    fn installed_map_on_missing_dir() {
        let map = installed_map(Path::new("/nonexistent-dir-xyz"));
        assert!(map.is_empty());
    }

    #[test]
    fn validate_entry_reports_problems() {
        let mut m = module("cover", "");
        m.downloads.clear();
        let issues = validate_entry(&m, "linux-x86_64");
        assert!(issues.iter().any(|s| s.contains("latest_version")));
        assert!(issues.iter().any(|s| s.contains("下载地址")));
    }

    #[test]
    fn validate_entry_accepts_good_record() {
        assert!(validate_entry(&module("cover", "1.0.0"), "linux-x86_64").is_empty());
    }

    #[test]
    fn validate_entry_rejects_malformed_hash() {
        let mut m = module("cover", "1.0.0");
        m.sha256.insert("linux-x86_64".into(), "zzz".into());
        let issues = validate_entry(&m, "linux-x86_64");
        assert!(issues.iter().any(|s| s.contains("sha256")));
    }

    #[test]
    fn parse_registry_reads_array() {
        let text = r#"[
            {"id":"cover","latest_version":"1.0.0",
             "downloads":{"linux-x86_64":"https://e/x"},
             "sha256":{"linux-x86_64":"abc"}}
        ]"#;
        let list = parse_registry(text).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "cover");
        assert_eq!(
            download_url_for(&list[0], "linux-x86_64"),
            Some("https://e/x")
        );
    }

    #[test]
    fn parse_registry_rejects_garbage() {
        assert!(parse_registry("not json").is_err());
    }

    #[test]
    fn expected_hash_is_normalized() {
        let mut m = module("cover", "1.0.0");
        m.sha256.insert("linux-x86_64".into(), "  ABCDEF  ".into());
        assert_eq!(
            expected_hash_for(&m, "linux-x86_64").as_deref(),
            Some("abcdef")
        );
        let mut empty = module("cover", "1.0.0");
        empty.sha256.insert("linux-x86_64".into(), "   ".into());
        assert_eq!(expected_hash_for(&empty, "linux-x86_64"), None);
    }

    #[test]
    fn sha256_matches_known_vector() {
        // 空串的 sha256 是公认常量，用来确认没接错库
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn describe_installed_reads_stem_and_version() {
        let p = PathBuf::from("/m/cover-linux-x86_64-1.2.3");
        let (id, v) = describe_installed(&p).unwrap();
        assert_eq!(id, "cover");
        assert_eq!(v, "1.2.3");
    }

    #[test]
    fn entry_from_info_roundtrip() {
        let info = ModuleInfo {
            id: "cover".into(),
            name: "Cover".into(),
            version: "1.0.0".into(),
            description: "d".into(),
            input_types: vec![],
            output_types: vec![],
            params: vec![],
            i18n: BTreeMap::new(),
            official: false,
            reusable: false,
        };
        let e = entry_from_info(&info, "linux-x86_64", "https://e/x", "abc");
        assert_eq!(e.id, "cover");
        assert_eq!(download_url_for(&e, "linux-x86_64"), Some("https://e/x"));
    }

    #[test]
    fn constants_match_doc() {
        const { assert!(CONNECT_TIMEOUT_SECS == 30) };
        const { assert!(READ_TIMEOUT_SECS == 60) };
        const { assert!(TOTAL_TIMEOUT_SECS == 600) };
        const { assert!(PROGRESS_STEP_BYTES > 0) };
    }
}
