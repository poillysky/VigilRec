//! 文件系统浏览器与路径防穿越（`docs/2-分层设计/16-L7接入层.md` §12.0b、`04-数据模型与API契约.md` §3.6，台账 L7-6）。
//!
//! # 威胁模型
//!
//! `/api/fs/*` 是**唯一一个把用户字符串直接变成文件系统操作**的入口。它要防的不是
//! 「用户手滑输错路径」，而是三种主动构造：
//!
//! 1. **字面穿越**：`../../../etc/passwd`、`a/../../..`、`....//`。靠「字符串里含
//!    `..` 就拒绝」防不住——`a/../b` 是合法路径，一律拒绝会让正常操作报错，用户
//!    于是要求放宽，最后什么也没防住。正确做法是**先归一化再看结果落在哪**。
//! 2. **绝对路径越界**：`/etc/shadow`、`C:\Windows\win.ini`。归一路径之后仍然
//!    在根之外，直接拒。
//! 3. **符号链接逃逸**：媒体根下有个 `link -> /etc`，路径 `link/passwd` 字面上
//!    完全在根内，但 `open` 之后读到的是 `/etc/passwd`。**必须对已存在的路径
//!    做 canonicalize 再比一次**。
//!
//! # 归一化与 canonicalize 的分工
//!
//! 词法归一化（[`normalize_lexical`]）不需要路径存在，用于「建目录」这类目标尚不
//! 存在的操作；canonicalize 需要路径存在，用于「列目录/读文件」这类真实访问。
//! 两者都要做，顺序是先词法（便宜、能挡住绝大多数构造）再 canonical（贵、兜住
//! 符号链接）。

use std::path::{Component, Path, PathBuf};

/// 隐藏文件前缀（`.DS_Store` 等噪音由调用方按需过滤）。
pub const HIDDEN_PREFIX: char = '.';

/// 一次目录列举的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DirListing {
    /// 请求的绝对路径（已归一化）。
    pub path: PathBuf,
    /// 父目录（已在根内则为 `None`，前端据此禁用「上一级」）。
    pub parent: Option<PathBuf>,
    /// 子项。
    pub entries: Vec<DirEntry>,
}

/// 目录项。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DirEntry {
    /// 完整路径。
    pub path: PathBuf,
    /// 文件名。
    pub name: String,
    /// 是否目录。
    pub is_dir: bool,
    /// 字节数（目录为 `None`）。
    pub size: Option<u64>,
    /// 修改时刻（墙钟毫秒）。
    pub mtime_ms: Option<i64>,
    /// 是否可执行（Unix 看权限位；其它平台看扩展名）。
    pub executable: bool,
}

impl DirEntry {
    /// 排序键：目录优先，然后按名字不区分大小写。
    pub fn sort_key(&self) -> (bool, String) {
        (!self.is_dir, self.name.to_ascii_lowercase())
    }
}

/// 文件系统操作错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsError {
    /// 空路径。
    Empty,
    /// 含 NUL 字节（POSIX 会截断，等于绕过所有检查）。
    Nul,
    /// 归一化后跑到根之外。
    OutsideRoots {
        /// 用户请求的原始路径。
        requested: String,
    },
    /// 目标不存在。
    NotFound {
        /// 路径。
        path: PathBuf,
    },
    /// 不是目录。
    NotDir {
        /// 路径。
        path: PathBuf,
    },
    /// 符号链接指向根之外。
    SymlinkEscape {
        /// 链接解析后的真实路径。
        resolved: PathBuf,
    },
    /// 已存在。
    Exists {
        /// 路径。
        path: PathBuf,
    },
    /// 其它 IO 错误。
    Io {
        /// 路径。
        path: PathBuf,
        /// 原因。
        detail: String,
    },
}

impl FsError {
    /// 稳定的错误码（前端按它选 i18n 文案）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Empty => "fs.empty",
            Self::Nul => "fs.invalid",
            Self::OutsideRoots { .. } => "fs.outside_roots",
            Self::NotFound { .. } => "fs.not_found",
            Self::NotDir { .. } => "fs.not_dir",
            Self::SymlinkEscape { .. } => "fs.outside_roots",
            Self::Exists { .. } => "fs.exists",
            Self::Io { .. } => "fs.io",
        }
    }

    /// 中文描述。
    pub fn message(&self) -> String {
        match self {
            Self::Empty => "路径为空".to_string(),
            Self::Nul => "路径包含非法字符".to_string(),
            Self::OutsideRoots { requested } => format!("路径超出允许范围：{requested}"),
            Self::NotFound { path } => format!("路径不存在：{}", path.display()),
            Self::NotDir { path } => format!("不是目录：{}", path.display()),
            Self::SymlinkEscape { resolved } => {
                format!("路径指向允许范围之外：{}", resolved.display())
            }
            Self::Exists { path } => format!("已存在：{}", path.display()),
            Self::Io { path, detail } => format!("{} 操作失败：{detail}", path.display()),
        }
    }
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for FsError {}

/// 词法归一化：消掉 `.`、折叠 `..`、统一分隔符。
///
/// 返回 `None` 表示 `..` 越过了路径起点（如 `../x`）——**这是拒绝而不是「钳到根」**。
/// 钳到根会让 `../../../etc/passwd` 变成 `/etc/passwd`（在根是 `/` 时直接逃逸），
/// 而返回 None 让调用方在归一化阶段就拦下，不必依赖后面的根检查。
///
/// 不做任何 IO：目标可以尚不存在（建目录场景）。
pub fn normalize_lexical(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    if raw.contains('\0') {
        return None;
    }
    // Windows 盘符（`C:`）与 UNC 前缀不参与归一化，原样保留第一个组件
    let path = Path::new(raw);
    let mut out: Vec<Component<'_>> = Vec::new();
    let mut depth: usize = 0;
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    // 越过起点：拒绝
                    return None;
                }
                // 回退一个普通组件（不越过 RootDir/Prefix）
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                    depth -= 1;
                } else {
                    return None;
                }
            }
            Component::Normal(part) => {
                out.push(Component::Normal(part));
                depth += 1;
            }
        }
    }
    if out.is_empty() {
        // 全部被 `.`/折叠消掉：当作「根」而不是错误
        return Some(PathBuf::from("."));
    }
    Some(out.iter().collect())
}

/// `child` 是否在 `root` 之内（含等于 root）。
///
/// 纯词法比较，**不做 canonicalize**。调用方在真正访问前还要再走一次
/// [`PathGuard::resolve_existing`] 挡符号链接。
pub fn is_inside(root: &Path, child: &Path) -> bool {
    if child == root {
        return true;
    }
    child.starts_with(root) && child != root.parent().unwrap_or(root)
}

/// 路径守卫：所有 `/api/fs/*` 的入口。
#[derive(Debug, Clone, Default)]
pub struct PathGuard {
    roots: Vec<PathBuf>,
    /// 根的 canonical 形式（挡符号链接逃逸用）。
    ///
    /// 两份都要留：macOS 的 `/var` 实际是 `/private/var` 的符号链接，用户传
    /// `/var/...` 时词法比较对不上 canonical 根，而 canonical 比较对不上用户给的
    /// 写法。只留一份会出现「同一路径一会被拒一会被放行」的随机行为。
    canonical_roots: Vec<PathBuf>,
}

impl PathGuard {
    /// 用一组允许的根构造。
    ///
    /// 根**会被 canonicalize**（媒体根通常是 `./media/staging` 这类相对路径，
    /// 不归一化就无法与用户给的绝对路径做前缀比较）。不存在的根被跳过——
    /// 首次启动时 staging 目录还没建，不该因此让整个文件浏览器不可用。
    pub fn new<I, P>(roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut list: Vec<PathBuf> = Vec::new();
        let mut canon_list: Vec<PathBuf> = Vec::new();
        for r in roots {
            let p = r.as_ref();
            let raw = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let canon = raw.clone();
            if !list.iter().any(|x| x == &p.to_path_buf()) {
                list.push(p.to_path_buf());
            }
            if !canon_list.iter().any(|x| x == &canon) {
                canon_list.push(canon);
            }
        }
        // 长根优先，让 `/a/b` 排在 `/a` 前面（判断「在哪个根下」时更精确）
        list.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        canon_list.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        Self {
            roots: list,
            canonical_roots: canon_list,
        }
    }

    /// 允许的根。
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// 绝对形式的根（给 `/api/fs/list` 回传给前端）。
    ///
    /// 配置里的根常写作 `./media/archive`，若原样回传，前端再拿来请求时会被
    /// [`Self::resolve`] 以 `default_root` 为基准拼成
    /// `.../media/staging/media/archive`，必然 `fs.not_found`。API 必须给绝对路径。
    pub fn absolute_roots(&self) -> Vec<String> {
        let cwd = std::env::current_dir().ok();
        self.canonical_roots
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    cwd.as_ref().map(|c| c.join(p)).unwrap_or_else(|| p.clone())
                }
            })
            .map(|p| p.display().to_string())
            .collect()
    }

    /// 是否配置了任何根。
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// 默认根（相对路径的基准）。没有根时返回 `None`。
    ///
    /// 返回 canonical 形式：相对路径拼到非 canonical 根上之后，`resolve_existing`
    /// 的 canonical 比较会因前缀不同而误判逃逸。
    pub fn default_root(&self) -> Option<&Path> {
        self.canonical_roots.first().map(|p| p.as_path())
    }

    /// 把用户输入解析成绝对路径（**不做 IO**，目标可不存在）。
    ///
    /// - 绝对路径：直接词法归一化；
    /// - 相对路径：以 `default_root` 为基准拼接；
    /// - 结果必须在某个根之内。
    pub fn resolve(&self, requested: &str) -> Result<PathBuf, FsError> {
        if requested.contains('\0') {
            return Err(FsError::Nul);
        }
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return match self.default_root() {
                Some(root) => Ok(root.to_path_buf()),
                None => Err(FsError::Empty),
            };
        }
        let raw = Path::new(trimmed);
        let joined: PathBuf = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            match self.default_root() {
                Some(root) => root.join(raw),
                None => raw.to_path_buf(),
            }
        };
        let normalized =
            normalize_lexical(&joined.to_string_lossy()).ok_or_else(|| FsError::OutsideRoots {
                requested: requested.to_string(),
            })?;
        if !self.contains(&normalized) {
            return Err(FsError::OutsideRoots {
                requested: requested.to_string(),
            });
        }
        Ok(normalized)
    }

    /// 解析并要求目标已存在，**且 canonicalize 后仍在根内**（挡符号链接逃逸）。
    pub fn resolve_existing(&self, requested: &str) -> Result<PathBuf, FsError> {
        let path = self.resolve(requested)?;
        let canon = path.canonicalize().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FsError::NotFound { path: path.clone() }
            } else {
                FsError::Io {
                    path: path.clone(),
                    detail: e.to_string(),
                }
            }
        })?;
        if !self.contains_canonical(&canon) {
            return Err(FsError::SymlinkEscape { resolved: canon });
        }
        Ok(canon)
    }

    /// 目标尚不存在时：把最深的已存在祖先 canonicalize，确认仍在根内。
    ///
    /// 词法 [`Self::resolve`] 挡不住「根内有一个符号链接目录指向根外，再在它下面
    /// 建目录 / 重命名」——字面上完全在根内，真实落点却在根外。
    fn ensure_ancestors_in_root(&self, path: &Path) -> Result<(), FsError> {
        let mut cur = path;
        loop {
            match cur.canonicalize() {
                Ok(canon) => {
                    if !self.contains_canonical(&canon) {
                        return Err(FsError::SymlinkEscape { resolved: canon });
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => match cur.parent() {
                    Some(parent) if parent != cur => cur = parent,
                    _ => return Ok(()),
                },
                Err(e) => {
                    return Err(FsError::Io {
                        path: cur.to_path_buf(),
                        detail: e.to_string(),
                    });
                }
            }
        }
    }

    /// 路径是否落在某个根之内（词法比较，用于尚未存在的目标）。
    ///
    /// **两份根都查**：用户可能用 `/var/...` 也可能用 `/private/var/...`（macOS
    /// 上前者是后者的符号链接），只查一份会让同一路径的两种写法一过一拒。
    pub fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| is_inside(root, path))
            || self
                .canonical_roots
                .iter()
                .any(|root| is_inside(root, path))
    }

    /// 路径是否落在某个**已 canonical 化**的根之内（挡符号链接逃逸）。
    pub fn contains_canonical(&self, path: &Path) -> bool {
        self.canonical_roots
            .iter()
            .any(|root| is_inside(root, path))
    }

    /// 列目录。
    ///
    /// `show_hidden=false` 过滤 `.` 开头的项；`exec_only=true` 只保留可执行文件与
    /// 目录（给「选 ffmpeg 路径」这类场景用）。排序**目录优先、名字不区分大小写**：
    /// 大小写敏感排序会让 `Zebra` 排在 `apple` 前面，与文件管理器习惯相反。
    pub fn list_dir(
        &self,
        requested: &str,
        show_hidden: bool,
        exec_only: bool,
    ) -> Result<DirListing, FsError> {
        let path = self.resolve_existing(requested)?;
        if !path.is_dir() {
            return Err(FsError::NotDir { path });
        }
        let mut entries: Vec<DirEntry> = Vec::new();
        let read = std::fs::read_dir(&path).map_err(|e| FsError::Io {
            path: path.clone(),
            detail: e.to_string(),
        })?;
        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if !show_hidden && name.starts_with(HIDDEN_PREFIX) {
                continue;
            }
            let child = item.path();
            let md = match item.metadata() {
                Ok(m) => m,
                // 单项 metadata 失败（权限/竞态删除）不该让整次列举失败
                Err(_) => continue,
            };
            let is_dir = md.is_dir();
            let executable = is_executable(&child, &md);
            if exec_only && !is_dir && !executable {
                continue;
            }
            entries.push(DirEntry {
                path: child,
                name,
                is_dir,
                size: if is_dir { None } else { Some(md.len()) },
                mtime_ms: md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64),
                executable,
            });
        }
        entries.sort_by_key(DirEntry::sort_key);
        let parent = path.parent().and_then(|p| {
            // 已在根上时不给「上一级」：给了也没用（点下去被拒），反而让用户以为能往上走
            if self.contains_canonical(p) && p != path {
                Some(p.to_path_buf())
            } else {
                None
            }
        });
        Ok(DirListing {
            path,
            parent,
            entries,
        })
    }

    /// 建目录（递归）。
    pub fn create_dir(&self, requested: &str) -> Result<PathBuf, FsError> {
        let path = self.resolve(requested)?;
        self.ensure_ancestors_in_root(&path)?;
        if path.exists() {
            return Err(FsError::Exists { path });
        }
        std::fs::create_dir_all(&path).map_err(|e| FsError::Io {
            path: path.clone(),
            detail: e.to_string(),
        })?;
        Ok(path)
    }

    /// 重命名/移动（源与目标都必须在本守卫的根内）。
    pub fn rename(&self, from: &str, to: &str) -> Result<PathBuf, FsError> {
        let src = self.resolve_existing(from)?;
        let dst = self.resolve(to)?;
        self.ensure_ancestors_in_root(&dst)?;
        if dst.exists() {
            return Err(FsError::Exists { path: dst });
        }
        std::fs::rename(&src, &dst).map_err(|e| FsError::Io {
            path: dst.clone(),
            detail: e.to_string(),
        })?;
        Ok(dst)
    }
}

/// 是否可执行。Unix 看 `mode & 0o111`；其它平台看扩展名（`.exe`/`.bat`/`.cmd`）。
///
/// Unix 上不能只看扩展名：`ffmpeg` 没有扩展名却是可执行的，而 `notes.txt` 有扩展名
/// 却不可执行——只按扩展名过滤会把两者都判错。
pub fn is_executable(path: &Path, md: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = path;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        path.extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .is_some_and(|e| matches!(e.as_str(), "exe" | "bat" | "cmd" | "com"))
    }
}

/// 列出可选盘符/挂载根。
///
/// Windows 枚举 `A:`–`Z:` 里存在的盘；其它平台只给 `/`（以及 `/Volumes` 若存在，
/// macOS 的外接盘都挂在那里）。
pub fn list_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for c in b'A'..=b'Z' {
            let drive = format!("{}:\\", c as char);
            if Path::new(&drive).exists() {
                out.push(drive);
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        let mut out = vec!["/".to_string()];
        if Path::new("/Volumes").is_dir() {
            out.push("/Volumes".to_string());
        }
        out
    }
}

/// 编码路径参数（`Content-Disposition` 的 `filename*=UTF-8''...` 用）。
///
/// 与 [`decode_path_param`] 互逆。响应头里不能出现非 ASCII 或引号，而录像文件名
/// 常含中文主播名，必须编码后放进 `filename*`，否则 `HeaderValue::from_str` 直接失败。
pub fn encode_path_param(raw: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
    const SET: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'&')
        .add(b'\'')
        .add(b'(')
        .add(b')')
        .add(b'*')
        .add(b',')
        .add(b'/')
        .add(b':')
        .add(b';')
        .add(b'<')
        .add(b'=')
        .add(b'>')
        .add(b'?')
        .add(b'@')
        .add(b'[')
        .add(b'\\')
        .add(b']')
        .add(b'{')
        .add(b'}');
    utf8_percent_encode(raw, SET).to_string()
}

/// 把 URL query 里的路径参数解码（`%2e%2e%2f` 必须先还原再检查）。
///
/// **顺序不能反**：先检查后解码的话，`%2e%2e%2f` 里看不到 `..`，检查通过，
/// 解码后却成了 `../`。
pub fn decode_path_param(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    fn guard_with(dir: &Path) -> PathGuard {
        PathGuard::new([dir])
    }

    #[test]
    fn lexical_normalisation_collapses_dots() {
        assert_eq!(normalize_lexical("a/b/../c").unwrap(), PathBuf::from("a/c"));
        assert_eq!(normalize_lexical("a/./b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(normalize_lexical("a//b").unwrap(), PathBuf::from("a/b"));
    }

    #[test]
    fn absolute_roots_can_be_passed_back() {
        let dir = std::env::temp_dir().join(format!("vigilrec-fsguard-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let g = guard_with(&dir);
        let roots = g.absolute_roots();
        assert_eq!(roots.len(), 1);
        assert!(
            Path::new(&roots[0]).is_absolute(),
            "API 必须回传绝对路径，否则回传会被当成 default_root 下的相对路径：{roots:?}"
        );
        // 前端会把 roots 原样再传给 /api/fs/list，这里必须解析回同一个根。
        assert_eq!(
            g.resolve(&roots[0]).unwrap(),
            g.default_root().unwrap().to_path_buf()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lexical_normalisation_rejects_escape() {
        assert!(normalize_lexical("../x").is_none());
        assert!(normalize_lexical("a/../../x").is_none());
        assert!(normalize_lexical("/../x").is_none());
    }

    #[test]
    fn lexical_normalisation_keeps_absolute_root() {
        assert_eq!(normalize_lexical("/a/../b").unwrap(), PathBuf::from("/b"));
    }

    #[test]
    fn lexical_normalisation_rejects_nul_and_empty() {
        assert!(normalize_lexical("").is_none());
        assert!(normalize_lexical("a\0b").is_none());
    }

    #[test]
    fn is_inside_rejects_sibling_prefix() {
        let root = Path::new("/media/root");
        assert!(is_inside(root, Path::new("/media/root/a")));
        assert!(is_inside(root, root));
        // 同前缀的兄弟目录不是子目录
        assert!(!is_inside(root, Path::new("/media/root2/a")));
        assert!(!is_inside(root, Path::new("/etc/passwd")));
    }

    #[test]
    fn resolve_keeps_relative_under_root() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let p = g.resolve("a/b").unwrap();
        assert!(p.starts_with(dir.path().canonicalize().unwrap()));
    }

    #[test]
    fn resolve_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let err = g.resolve("../../etc/passwd").unwrap_err();
        assert_eq!(err.code(), "fs.outside_roots");
    }

    #[test]
    fn resolve_rejects_absolute_outside() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        assert!(g.resolve("/etc/passwd").is_err());
    }

    #[test]
    fn resolve_accepts_absolute_inside() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let target = dir.path().join("x.txt");
        fs::write(&target, b"hi").unwrap();
        let canon = target.canonicalize().unwrap();
        assert_eq!(g.resolve(canon.to_str().unwrap()).unwrap(), canon);
    }

    #[test]
    fn resolve_empty_returns_root() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        assert_eq!(g.resolve("").unwrap(), dir.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_rejects_nul() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        assert_eq!(g.resolve("a\0b").unwrap_err().code(), "fs.invalid");
    }

    #[test]
    fn symlink_escape_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"s").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            let g = guard_with(dir.path());
            // 字面上完全在根内
            let lex = g.resolve("link/secret.txt").unwrap();
            assert!(lex.starts_with(dir.path().canonicalize().unwrap()));
            // canonicalize 之后逃逸
            let err = g.resolve_existing("link/secret.txt").unwrap_err();
            assert_eq!(err.code(), "fs.outside_roots");
            assert!(matches!(err, FsError::SymlinkEscape { .. }));
        }
    }

    #[test]
    fn list_dir_sorts_dirs_first() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("b.txt"), b"1").unwrap();
        fs::create_dir(dir.path().join("a_dir")).unwrap();
        fs::write(dir.path().join("A.txt"), b"1").unwrap();
        let g = guard_with(dir.path());
        let listing = g.list_dir("", false, false).unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a_dir", "A.txt", "b.txt"]);
    }

    #[test]
    fn list_dir_hides_dotfiles_by_default() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".hidden"), b"1").unwrap();
        fs::write(dir.path().join("shown"), b"1").unwrap();
        let g = guard_with(dir.path());
        let plain = g.list_dir("", false, false).unwrap();
        assert_eq!(plain.entries.len(), 1);
        let all = g.list_dir("", true, false).unwrap();
        assert_eq!(all.entries.len(), 2);
    }

    #[test]
    fn list_dir_exec_only_filters_plain_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("plain.txt"), b"1").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exe = dir.path().join("ffmpeg");
            fs::write(&exe, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let g = guard_with(dir.path());
        let listing = g.list_dir("", false, true).unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"sub"), "目录必须保留：{names:?}");
        assert!(!names.contains(&"plain.txt"));
        #[cfg(unix)]
        assert!(names.contains(&"ffmpeg"));
    }

    #[test]
    fn list_dir_reports_no_parent_at_root() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let listing = g.list_dir("", false, false).unwrap();
        assert!(listing.parent.is_none(), "根目录不该给上一级");
    }

    #[test]
    fn list_dir_gives_parent_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let g = guard_with(dir.path());
        let listing = g.list_dir("sub", false, false).unwrap();
        assert_eq!(listing.parent.unwrap(), dir.path().canonicalize().unwrap());
    }

    #[test]
    fn list_dir_rejects_file_target() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), b"1").unwrap();
        let g = guard_with(dir.path());
        let err = g.list_dir("f.txt", false, false).unwrap_err();
        assert_eq!(err.code(), "fs.not_dir");
    }

    #[test]
    fn list_dir_missing_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        assert_eq!(
            g.list_dir("nope", false, false).unwrap_err().code(),
            "fs.not_found"
        );
    }

    #[test]
    fn create_dir_makes_nested_and_refuses_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let made = g.create_dir("a/b/c").unwrap();
        assert!(made.is_dir());
        assert_eq!(g.create_dir("a/b/c").unwrap_err().code(), "fs.exists");
    }

    #[test]
    fn create_dir_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        assert!(g.create_dir("../escape").is_err());
    }

    #[test]
    fn rename_moves_within_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"1").unwrap();
        let g = guard_with(dir.path());
        let dst = g.rename("a.txt", "b.txt").unwrap();
        assert!(dst.ends_with("b.txt"));
        assert!(!dir.path().join("a.txt").exists());
    }

    #[test]
    fn rename_refuses_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"1").unwrap();
        fs::write(dir.path().join("b.txt"), b"2").unwrap();
        let g = guard_with(dir.path());
        assert_eq!(g.rename("a.txt", "b.txt").unwrap_err().code(), "fs.exists");
    }

    #[test]
    fn multiple_roots_are_all_accepted() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let g = PathGuard::new([a.path(), b.path()]);
        assert!(g.resolve(a.path().to_str().unwrap()).is_ok());
        assert!(g.resolve(b.path().to_str().unwrap()).is_ok());
        assert_eq!(g.roots().len(), 2);
        // canonical 根也必须被接受（macOS 的 /var → /private/var）
        assert!(g
            .resolve(b.path().canonicalize().unwrap().to_str().unwrap())
            .is_ok());
    }

    #[test]
    fn decode_path_param_decodes_before_checks() {
        assert_eq!(decode_path_param("..%2Fetc"), "../etc");
        assert_eq!(decode_path_param("%2e%2e%2f"), "../");
        assert_eq!(decode_path_param("a%20b"), "a b");
    }

    #[test]
    fn decoded_traversal_is_still_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let g = guard_with(dir.path());
        let raw = "..%2F..%2Fetc%2Fpasswd";
        assert!(g.resolve(&decode_path_param(raw)).is_err());
    }

    #[test]
    fn drives_are_non_empty() {
        assert!(!list_drives().is_empty());
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(FsError::Empty.code(), "fs.empty");
        assert_eq!(
            FsError::OutsideRoots {
                requested: "x".into()
            }
            .code(),
            "fs.outside_roots"
        );
        assert_eq!(
            FsError::NotFound {
                path: PathBuf::from("/x")
            }
            .code(),
            "fs.not_found"
        );
    }
}
