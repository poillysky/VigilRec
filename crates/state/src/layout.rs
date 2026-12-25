//! 路径拼装唯一入口（对齐 `docs/3-专题/18-分片落盘与转移.md` §1）。
//!
//! 全项目**只有这里**拼媒体/索引/归档/临时路径。散落各处手拼 `format!` 的结果是
//! 「staging 和 archive 的 `<stem>` 口径不一致」——恢复时按名字配不上，归档时同名
//! 覆盖。所以这里把口径写成函数，别处只许调。
//!
//! # 目录契约
//!
//! ```text
//! media/staging/<platform>/<host>/<YYYYMMDD>/<stem>.mp4|flv
//! media/staging/<platform>/<host>/<YYYYMMDD>/<stem>.idx
//! media/archive/<template 渲染结果>
//! media/damaged/<...>                   损坏/孤儿产物（与 staging 同级）
//! data/state/VigilRec.redb              状态库（运行态）
//! data/secrets/auth_pass                访问密码（凭据）
//! ```
//!
//! `data/` 只作根锚点，下分两个子目录：`state/` 全是可备份、可迁移、不含凭据
//! 的运行态；`secrets/` 全是凭据（密码、Agora 身份与 token、MTProto 密钥与
//! 会话、平台登录态），权限收紧且不进备份产物。
//!
//! # `<stem>` 两种口径
//!
//! - **开合并且会切分**：`<host>_<YYYYMMDD_HHMMSS>-P<part:02>`
//!   （一个 part 一个文件，合并后归档成一个）
//! - **关合并或单片**：`<host>_<YYYYMMDD_HHMMSS>_<seq:06>`
//!
//! 两种口径下 `<stem>` 都与媒体、索引、归档三处共用**同一个** `started_ms`。
//! 用 `SystemTime::now()` 各算一次就会出现「媒体叫 120000、索引叫 120001」。
//!
//! # 为什么不在 `<stem>` 里塞平台名
//!
//! 平台已经是一级目录（`<platform>/<host>/<date>/`）。塞进 `<stem>` 后归档模板
//! `{platform}/{host}/{date}/{host}_{date}_{time}` 会把平台名重复一遍。

use std::path::{Component, Path, PathBuf};

use vigilrec_config::{Config, OutputConfig};

/// 索引路径派生（唯一实现在 `config::paths`，这里再导出给录制侧使用）。
pub use vigilrec_config::paths::index_path;

/// 默认数据目录（相对进程工作目录，与 `config.yml` 同级）。
pub const DEFAULT_DATA_DIR: &str = "./data";

/// 单个会话在 staging 的文件组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPaths {
    /// 会话目录（`<staging>/<platform>/<host>/<YYYYMMDD>`）。
    pub dir: PathBuf,
    /// 媒体文件。
    pub media: PathBuf,
    /// 分片索引（`<stem>.idx`）。
    pub index: PathBuf,
}

impl SessionPaths {
    /// 媒体文件后缀（`mp4` / `flv`）。
    pub fn ext(&self) -> &str {
        self.media
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
    }
}

/// 落盘布局。
#[derive(Debug, Clone)]
pub struct Layout {
    /// 第一 staging 根（兼容单根调用方；多根时等于 `staging_roots[0]`）。
    staging: PathBuf,
    /// 全部 staging 根（非空）。会话按 `<platform>/<host>` 稳定哈希选根，
    /// 同一房间在整个 run 期间粘在同一根上。
    staging_roots: Vec<PathBuf>,
    archive: PathBuf,
    damaged: PathBuf,
    data_dir: PathBuf,
    container: String,
    file_template: String,
    /// staging 文件命名模板（单场/单片 stem，切分后缀 `-P<nn>` 由代码 append）。
    staging_template: String,
}

/// staging 命名默认模板：与历史硬编码 `{host}_{datetime}_{seq:06}` 完全等价。
pub const DEFAULT_STAGING_TEMPLATE: &str = "{platform}/{host}/{date}/{host}_{date}_{time}";

/// `damaged` 目录：与 `staging` 同级（`<media>/damaged`）。
///
/// 默认布局下 `./media/staging` → `./media/damaged`；域隔离时
/// `/mnt/nsfw/staging` → `/mnt/nsfw/damaged`，与 `staging` 并列。
/// staging 是单段相对路径（无父目录）时退回其子目录，避免拼出空路径。
fn damaged_for(staging: &Path) -> PathBuf {
    staging
        .parent()
        .map(|p| p.join("damaged"))
        .unwrap_or_else(|| staging.join("damaged"))
}

/// FNV-1a 64：跨进程稳定的哈希（`DefaultHasher` 不保证跨版本/跨进程一致）。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl Layout {
    /// 从配置构建。
    ///
    /// `output.staging` / `output.archive` 为空时回落到 `./media/staging`、
    /// `./media/archive`（与 `OutputConfig::default()` 同口径）；`container`
    /// 只接受 `mp4` / `flv`，其它值按 `mp4` 处理（写了 `ts` 也不会产 TS 文件，
    /// 静默按 mp4 走比运行时产出后缀与内容不符的文件好）。
    ///
    /// 数据目录固定 `./data`：它不在 `config.yml` 里，属于部署约定（18§1），
    /// 需要改就用 [`Self::with_data_dir`]。
    pub fn from_config(cfg: &Config) -> Self {
        Self::new(&cfg.output, &cfg.recorder.file_template, DEFAULT_DATA_DIR)
            .with_staging_template(&cfg.recorder.staging_template)
    }

    /// 覆盖 staging 命名模板（空串回落 [`DEFAULT_STAGING_TEMPLATE`]）。
    pub fn with_staging_template(mut self, tpl: &str) -> Self {
        let t = tpl.trim();
        if !t.is_empty() {
            self.staging_template = t.to_string();
        }
        self
    }

    /// 覆盖数据目录（状态库、token 落盘都在这里）。
    pub fn with_data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        let d = dir.into();
        if !d.as_os_str().is_empty() {
            self.data_dir = d;
        }
        self
    }

    /// 覆盖 staging / archive 根（域 Profile 隔离用，07§4.1）。
    ///
    /// 只改两个根，`container` / `file_template` / `data_dir` 沿用全局——归档
    /// 命名模板与容器是部署口径，不该随域变化；变的只是「落到哪块盘」。
    /// 空串表示该域没配独立根，保持原值。`damaged` 跟着 staging 的**父目录**走：
    /// 它与 `staging` 同级（`<media>/damaged`），换了根还指旧根就会把坏产物写回
    /// 另一个域。
    pub fn with_roots(mut self, staging: &str, archive: &str) -> Self {
        let s = staging.trim();
        if !s.is_empty() {
            self.staging = PathBuf::from(s);
            // 域/平台覆盖是单根语义：显式给了根就重置多根列表，避免哈希仍把
            // 房间分流到全局的其它根上。
            self.staging_roots = vec![self.staging.clone()];
            self.damaged = damaged_for(&self.staging);
        }
        let a = archive.trim();
        if !a.is_empty() {
            self.archive = PathBuf::from(a);
        }
        self
    }

    /// 直接构造。
    pub fn new(out: &OutputConfig, file_template: &str, data_dir: &str) -> Self {
        // 多根：非空时优先；空/全空白则回落到 `staging`（含默认值）。
        let mut roots: Vec<PathBuf> = Vec::with_capacity(out.staging_roots.len());
        for root in &out.staging_roots {
            let t = root.trim();
            if t.is_empty() {
                continue;
            }
            let p = PathBuf::from(t);
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
        let staging = if roots.is_empty() {
            if out.staging.trim().is_empty() {
                PathBuf::from("./media/staging")
            } else {
                PathBuf::from(out.staging.trim())
            }
        } else {
            roots[0].clone()
        };
        if roots.is_empty() {
            roots.push(staging.clone());
        }
        let staging_roots = roots;
        let archive = if out.archive.trim().is_empty() {
            PathBuf::from("./media/archive")
        } else {
            PathBuf::from(out.archive.trim())
        };
        let damaged = damaged_for(&staging);
        let data_dir = if data_dir.trim().is_empty() {
            PathBuf::from("./data")
        } else {
            PathBuf::from(data_dir.trim())
        };
        let container = match out.container.trim().to_ascii_lowercase().as_str() {
            "flv" => "flv".to_string(),
            _ => "mp4".to_string(),
        };
        Self {
            staging,
            staging_roots,
            archive,
            damaged,
            data_dir,
            container,
            file_template: file_template.to_string(),
            staging_template: DEFAULT_STAGING_TEMPLATE.to_string(),
        }
    }

    /// 第一 staging 根（兼容单根调用方）。
    pub fn staging(&self) -> &Path {
        &self.staging
    }

    /// 全部 staging 根（非空）。
    pub fn staging_roots(&self) -> &[PathBuf] {
        &self.staging_roots
    }

    /// staging 根的选择：`FNV-1a(<platform>/<host>) % 根数`。
    ///
    /// 用稳定哈希而不是 `DefaultHasher`/随机数：同一房间跨进程重启、跨 run
    /// 必须落在同一个根上，否则 `recover`/`janitor` 的「路径是否被引用」会错位。
    pub fn root_for(&self, platform: &str, host: &str) -> &Path {
        let mut key = String::with_capacity(platform.len() + host.len() + 1);
        key.push_str(platform);
        key.push('/');
        key.push_str(host);
        let idx = (fnv1a(key.as_bytes()) % self.staging_roots.len() as u64) as usize;
        &self.staging_roots[idx]
    }

    /// 某个 staging 路径所属的根（找不到前缀时退回第一根）。
    ///
    /// 收空目录必须停在**该会话所在的根**：多根下用全局第一根当边界，会把
    /// 第二根的 `platform/host` 目录当成「根下多余层级」一路删空。
    pub fn staging_root_of<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.staging_roots
            .iter()
            .find(|r| path.starts_with(r))
            .map(PathBuf::as_path)
            .unwrap_or(&self.staging)
    }

    /// 某个 staging 路径对应的 `damaged/` 目录（与它所在根同级）。
    pub fn damaged_of(&self, path: &Path) -> PathBuf {
        damaged_for(self.staging_root_of(path))
    }

    /// archive 根。
    pub fn archive(&self) -> &Path {
        &self.archive
    }

    /// 损坏/孤儿产物目录。
    pub fn damaged(&self) -> &Path {
        &self.damaged
    }

    /// 数据根目录（`state_dir` / `secrets_dir` 的父目录）。
    ///
    /// 只作根锚点，不要直接往里写文件：运行态进 [`Self::state_dir`]，
    /// 凭据进 [`Self::secrets_dir`]。
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 运行态目录：状态库、事件流水、封面缓存、ML 模型、后处理 meta。
    ///
    /// 可整体备份/迁移；不含任何凭据。
    pub fn state_dir(&self) -> PathBuf {
        self.data_dir.join("state")
    }

    /// 凭据目录：访问密码、Agora 身份与 token、MTProto 密钥/会话。
    ///
    /// 权限收紧、不进备份产物、禁止进日志/事件/git。
    pub fn secrets_dir(&self) -> PathBuf {
        self.data_dir.join("secrets")
    }

    /// 状态库文件。
    pub fn state_db(&self) -> PathBuf {
        self.state_dir().join("VigilRec.redb")
    }

    /// 容器后缀（`mp4` / `flv`）。
    pub fn container(&self) -> &str {
        &self.container
    }

    /// 会话目录（`<staging>/<platform>/<host>/<YYYYMMDD>`）。
    ///
    /// `platform` 与 `host` 会先 [`sanitize_component`]：它们来自 URL 与配置，
    /// 带 `../` 就能写到 staging 外面去。
    pub fn session_dir(&self, platform: &str, host: &str, started_ms: i64) -> PathBuf {
        self.root_for(platform, host)
            .join(sanitize_component(platform))
            .join(sanitize_component(host))
            .join(date_dir(started_ms))
    }

    /// 会话文件组（媒体 + 索引），`part` 为 `Some` 时用 `<stem>-P<part:02>` 口径。
    pub fn session(
        &self,
        platform: &str,
        host: &str,
        started_ms: i64,
        part: Option<u32>,
    ) -> SessionPaths {
        self.session_with(platform, host, started_ms, part, &self.container)
    }

    /// 同 [`Self::session`]，但**媒体后缀由调用方给**。
    ///
    /// 录制产物的真实容器取决于收流协议，不是全局配置能决定的：HLS 的 fMP4
    /// 分片是 `mp4`、HLS 的经典分片是 `ts`、FLV 是 `flv`。把 TS 字节写进
    /// `.mp4` 文件名，归档后播放器要么打不开、要么把「能播」误判成「文件坏了」。
    /// 配置里的 `output.container` 只表达「归档想要什么容器」，不是
    /// 「staging 里现在是什么」。
    pub fn session_with(
        &self,
        platform: &str,
        host: &str,
        started_ms: i64,
        part: Option<u32>,
        container: &str,
    ) -> SessionPaths {
        let dir = self.session_dir(platform, host, started_ms);
        let stem = session_stem(host, started_ms, part);
        let media = dir.join(format!("{stem}.{}", normalize_container(container)));
        let index = vigilrec_config::paths::index_path(&media);
        SessionPaths { dir, media, index }
    }

    /// 单片口径（按 `staging_template` 渲染；默认 `{platform}/{host}/{date}/{host}_{date}_{time}`）。
    pub fn session_single(
        &self,
        platform: &str,
        host: &str,
        started_ms: i64,
        seq: u64,
    ) -> SessionPaths {
        self.session_single_with(platform, host, started_ms, seq, &self.container)
    }

    /// 同 [`Self::session_single`]，但**媒体后缀由调用方给**。
    ///
    /// 与 [`Self::session_with`] 同理：单片也会录 HLS 经典 TS 分片（后缀 `ts`）或
    /// FLV（`flv`），不能一律按全局 `output.container`（归档目标）命名 staging 文件。
    pub fn session_single_with(
        &self,
        platform: &str,
        host: &str,
        started_ms: i64,
        seq: u64,
        container: &str,
    ) -> SessionPaths {
        let stem = render_staging(&self.staging_template, platform, host, started_ms, seq);
        // staging 模板现为「含多级目录的完整相对路径」口径，与 archive 的
        // `file_template` 风格一致：`{platform}/{host}/{date}/{host}_{date}_{time}`。
        // 目录 = stem 的父级、文件名 = stem 末段；渲染后只保留 `Component::Normal`
        // 段（防 `../` 越界），拼到 staging 根下。
        let stem_path = Path::new(&stem);
        let mut dir = self.root_for(platform, host).to_path_buf();
        if let Some(parent) = stem_path.parent() {
            for comp in parent.components() {
                if let Component::Normal(part) = comp {
                    dir.push(part);
                }
            }
        }
        let base = stem_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| stem.clone());
        let media = dir.join(format!("{base}.{}", normalize_container(container)));
        let index = vigilrec_config::paths::index_path(&media);
        SessionPaths { dir, media, index }
    }

    /// 渲染 staging stem 基名（不含切分后缀、不带扩展名）。
    ///
    /// 切分时 part0 与后续 part 都基于同一个 `started_ms`/`seq` 渲染，
    /// 只靠 [`session_stem_from`] 追加 `-P<nn>` 区分，保证「同一 run 各 part 前缀一致」。
    pub fn staging_stem(&self, platform: &str, host: &str, started_ms: i64, seq: u64) -> String {
        render_staging(&self.staging_template, platform, host, started_ms, seq)
    }

    /// 归档目标路径（按 `recorder.file_template` 渲染）。
    ///
    /// 模板变量只有五个：`{platform}` `{host}` `{date}` `{time}` `{datetime}`。
    /// 扩展名不在模板里——归档容器由 [`Self::archive_path_as`] 决定。
    /// 渲染后只保留 `Component::Normal`——`{host}` 被填成 `../../etc` 时不能
    /// 真的往 staging 外写。
    pub fn archive_path(&self, vars: &TemplateVars<'_>) -> PathBuf {
        self.archive_path_as(vars, &self.container)
    }

    /// 同 [`Self::archive_path`]，但归档容器由调用方给。
    ///
    /// 归档目标永远是**播放友好的容器**（`output.container`，默认 `mp4`），
    /// 而 staging 里的原始容器可能是 `ts`/`flv`——两者在收尾时用 `-c copy`
    /// 换封装（18§4.3「非 mp4 源先换封装，失败则保留原容器并告警」）。
    pub fn archive_path_as(&self, vars: &TemplateVars<'_>, container: &str) -> PathBuf {
        let rendered = render_template(&self.file_template, vars);
        let mut out = self.archive.clone();
        for comp in Path::new(&rendered).components() {
            if let Component::Normal(part) = comp {
                out.push(part);
            }
        }
        let want = normalize_container(container);
        // 模板只写了目录（或以 `/` 结尾）时补一个文件名，否则 rename 会失败
        if out.extension().is_none() {
            out.push(format!("{}.{}", vars.host, want));
        } else if out
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| !e.eq_ignore_ascii_case(&want))
        {
            // 模板里硬写了 `.mp4` 但真实容器是 `ts`（换封装失败保留原容器）
            // 时必须改后缀：后缀是播放器选解复用器的第一依据，`.mp4` 里装
            // TS 字节会打不开，用户只会以为录像坏了。
            out.set_extension(&want);
        }
        out
    }

    /// 同目录下的临时文件（跨设备转移用）。
    pub fn temp_beside(path: &Path, tag: &str) -> PathBuf {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        dir.join(format!(".tmp-{}-{}-{}", std::process::id(), tag, name))
    }

    /// 同目录下的临时**目录**名（合并工作目录用）。
    ///
    /// 不能复用 [`Self::temp_beside`]：那个要保留扩展名给临时文件；目录名
    /// 带 `.flv` 会被用户误认为视频文件。这里去扩展名并显式加 `-work`。
    pub fn temp_dir_beside(path: &Path, tag: &str) -> PathBuf {
        let stem = path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        dir.join(format!(".tmp-{}-{}-{}-work", std::process::id(), tag, stem))
    }
}

/// 模板变量。
#[derive(Debug, Clone, Copy)]
pub struct TemplateVars<'a> {
    /// 平台。
    pub platform: &'a str,
    /// 房间/主播名。
    pub host: &'a str,
    /// 会话起点毫秒。
    pub started_ms: i64,
}

impl TemplateVars<'_> {
    /// `YYYYMMDD`。
    pub fn date(&self) -> String {
        date_dir(self.started_ms)
    }

    /// `HHMMSS`。
    pub fn time(&self) -> String {
        timestamp(self.started_ms)
            .split('_')
            .nth(1)
            .unwrap_or("000000")
            .to_string()
    }

    /// `YYYYMMDD_HHMMSS`。
    pub fn datetime(&self) -> String {
        timestamp(self.started_ms)
    }
}

/// 渲染归档模板。
///
/// 未知变量原样保留（`{foo}` → `{foo}`），方便用户在模板写错时一眼看出来，
/// 而不是被悄悄替换成空串导致所有文件挤在同一个目录。
pub fn render_template(tpl: &str, vars: &TemplateVars<'_>) -> String {
    let platform = sanitize_component(vars.platform);
    let host = sanitize_component(vars.host);
    let date = vars.date();
    let time = vars.time();
    let datetime = vars.datetime();
    let mut out = String::with_capacity(tpl.len() + 32);
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let Some(close) = tail.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &tail[..close];
        match key {
            "platform" | "site" => out.push_str(&platform),
            "host" => out.push_str(&host),
            "date" => out.push_str(&date),
            "time" => out.push_str(&time),
            "datetime" => out.push_str(&datetime),
            other => {
                out.push('{');
                out.push_str(other);
                out.push('}');
            }
        }
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// 渲染 staging 命名模板（不含切分后缀，后缀由 [`session_stem_from`] 追加）。
///
/// 变量：`{platform}`（别名 `{site}`）`{host}` `{date}` `{time}` `{datetime}`
/// `{seq}`（会话序号，补零 6 位）。未知变量原样保留。渲染结果是单个路径段，
/// `{host}` 等已过 [`sanitize_component`]，可安全拼进 staging 目录。
pub fn render_staging(tpl: &str, platform: &str, host: &str, started_ms: i64, seq: u64) -> String {
    let platform = sanitize_component(platform);
    let host = sanitize_component(host);
    let vars = TemplateVars {
        platform: &platform,
        host: &host,
        started_ms,
    };
    let date = vars.date();
    let time = vars.time();
    let datetime = vars.datetime();
    let seq6 = format!("{seq:06}");
    let mut out = String::with_capacity(tpl.len() + 32);
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let Some(close) = tail.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &tail[..close];
        match key {
            "platform" => out.push_str(&platform),
            "site" => out.push_str(&platform),
            "host" => out.push_str(&host),
            "date" => out.push_str(&date),
            "time" => out.push_str(&time),
            "datetime" => out.push_str(&datetime),
            "seq" => out.push_str(&seq6),
            other => {
                out.push('{');
                out.push_str(other);
                out.push('}');
            }
        }
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// 会话 `<stem>`（历史硬编码口径）。
///
/// `part == Some(n)` → `<host>_<YYYYMMDD_HHMMSS>-P<n:02>`；`None` → `<host>_<YYYYMMDD_HHMMSS>`。
/// 对齐参考项目 girlscam（Rust）`crates/state/src/layout.rs:145 session_stem`：
/// 开启合并时 `<host>_<stamp>-P<part:02>`（part 从 1 起、补零两位、共用同场 started_ms）。
pub fn session_stem(host: &str, started_ms: i64, part: Option<u32>) -> String {
    let base = format!("{}_{}", sanitize_component(host), timestamp(started_ms));
    session_stem_from(&base, part)
}

/// 在已渲染的 stem 基名上追加切分后缀：`Some(n)` → `<base>-P<n:02>`；`None` → `<base>`。
pub fn session_stem_from(base: &str, part: Option<u32>) -> String {
    match part {
        Some(n) => format!("{base}-P{n:02}"),
        None => base.to_string(),
    }
}

/// 把 stem 里内嵌的 `YYYYMMDD_HHMMSS` 换成新时刻（续录 part 用**自己**的开录时间命名）。
///
/// 识别 `{date}_{time}` / `{datetime}` 的渲染结果，替换**最后一个**合法时间戳；
/// 找不到返回 `None`，调用方回落到 [`session_stem`]。只动时间戳，host 前缀与
/// 自定义模板里的其它段原样保留。
pub fn restamp_stem(base: &str, started_ms: i64) -> Option<String> {
    let bytes = base.as_bytes();
    if bytes.len() < 15 {
        return None;
    }
    let is_digit = |b: &u8| b.is_ascii_digit();
    let mut found: Option<(usize, usize)> = None;
    for i in 0..=bytes.len() - 15 {
        let win = &bytes[i..i + 15];
        if win[..8].iter().all(is_digit) && win[8] == b'_' && win[9..].iter().all(is_digit) {
            found = Some((i, i + 15));
        }
    }
    let (start, end) = found?;
    Some(format!(
        "{}{}{}",
        &base[..start],
        timestamp(started_ms),
        &base[end..]
    ))
}

/// 剥掉 stem 末尾的 `-P<digits>`；不是分片后缀则原样返回。
pub fn strip_part_suffix(stem: &str) -> &str {
    if let Some((head, tail)) = stem.rsplit_once('-') {
        let mut chars = tail.chars();
        if chars.next() == Some('P')
            && !chars.as_str().is_empty()
            && chars.as_str().chars().all(|c| c.is_ascii_digit())
        {
            return head;
        }
    }
    stem
}

/// 由当前 part 的媒体路径推出下一个 part 的媒体路径（`-P<nn>` 递增 + 重打时间戳）。
///
/// 自定义模板里没有 `YYYYMMDD_HHMMSS` 时，[`restamp_stem`] 返回 `None`，退回基名。
#[must_use]
pub fn next_part_media_path(current: &Path, started_ms: i64, part_no: u32) -> PathBuf {
    let dir = current.parent().unwrap_or_else(|| Path::new(""));
    let raw = current
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("part");
    let base = strip_part_suffix(raw);
    let stem = restamp_stem(base, started_ms).unwrap_or_else(|| base.to_string());
    let ext = current
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");
    dir.join(format!("{stem}-P{:02}.{ext}", part_no.saturating_add(1)))
}

/// 关闭合并（part0 未带 `-P` 后缀）首次切分时，把 part0 的媒体与同名 `.idx`
/// 就地改名为 `-P01`，避免首个续片出现 `-P02` 空档。
///
/// 返回改名后的 `(media, index)`；已带 `-P<nn>` 或改名失败时原样返回（调用方
/// 保留原路径继续运行，不因改名失败中断录制）。
#[must_use]
pub fn promote_part0_files(media: &Path, index: &Path) -> (PathBuf, PathBuf) {
    let raw = media.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if raw.is_empty() || strip_part_suffix(raw) != raw {
        return (media.to_path_buf(), index.to_path_buf());
    }
    let dir = media.parent().unwrap_or_else(|| Path::new(""));
    let ext = media.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let promoted = dir.join(format!("{raw}-P01.{ext}"));
    // 目标已存在（上次失败残留/同名旧片）时不能直接 rename——Unix rename 会
    // 静默覆盖旧 P01，把已有媒体打死。放弃改名，退回原路径继续。
    if promoted.exists() {
        tracing::warn!(
            path = %promoted.display(),
            "part0 的 -P01 目标已存在，放弃改名（首个续片编号仍从 P02 起）"
        );
        return (media.to_path_buf(), index.to_path_buf());
    }
    if let Err(e) = std::fs::rename(media, &promoted) {
        tracing::warn!(
            error = %e,
            path = %media.display(),
            "part0 改名 -P01 失败，首个续片编号仍从 P02 起"
        );
        return (media.to_path_buf(), index.to_path_buf());
    }
    let promoted_index = index_path(&promoted);
    if index.exists() {
        if let Err(e) = std::fs::rename(index, &promoted_index) {
            // 媒体已改名但 .idx 没跟上：回滚媒体改名，保证 (media, index) 仍成对。
            tracing::warn!(error = %e, path = %index.display(), "part0 的 .idx 改名失败，回滚");
            let _ = std::fs::rename(&promoted, media);
            return (media.to_path_buf(), index.to_path_buf());
        }
    }
    (promoted, promoted_index)
}

/// 归一容器名（小写，只认 `mp4` / `flv` / `ts`，其它回落 `mp4`）。
///
/// 只认这三种：录制产物就这三种形态，多一个取值意味着某处漏了换封装。
pub fn normalize_container(container: &str) -> String {
    match container.trim().to_ascii_lowercase().as_str() {
        "flv" => "flv".to_string(),
        "ts" => "ts".to_string(),
        _ => "mp4".to_string(),
    }
}

/// 路径段清洗：保留 Unicode 字母数字，替换掉分隔符与控制符，限长 64。
///
/// 保留 Unicode 是有意的——主播名常是中文/emoji，全转下划线后一堆房间会撞成同名。
pub fn sanitize_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let bad = matches!(
            ch,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
        ) || ch.is_control();
        out.push(if bad { '_' } else { ch });
    }
    // `..` 必须在替换 `..` 之前先处理掉：`../../etc` 替换分隔符后是 `_.._.._etc`，
    // 它不含路径分隔符（安全），但首段仍以点开头，Windows 上会被当相对路径。
    let cleaned: String = out
        .split('_')
        .map(|seg| seg.trim_matches('.'))
        .collect::<Vec<_>>()
        .join("_");
    let trimmed = cleaned.trim().trim_matches('.').trim();
    let mut s = if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    };
    if s.chars().count() > 64 {
        s = s.chars().take(64).collect();
        s = s.trim_end_matches([' ', '.']).to_string();
        if s.is_empty() {
            s = "unknown".to_string();
        }
    }
    // Windows 保留名：即便目标平台是 Linux，归档可能落在 SMB 共享上
    const RESERVED: [&str; 22] = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    if RESERVED.contains(&s.to_ascii_lowercase().as_str()) {
        s.push('_');
    }
    s
}

/// `YYYYMMDD`（本地时区）。
pub fn date_dir(ms: i64) -> String {
    let (y, m, d, _, _, _) = civil(ms);
    format!("{y:04}{m:02}{d:02}")
}

/// `YYYYMMDD_HHMMSS`（本地时区）。
pub fn timestamp(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil(ms);
    format!("{y:04}{m:02}{d:02}_{hh:02}{mm:02}{ss:02}")
}

/// `YYYYMMDD_HHMMSS`（本地时区）→ 毫秒时间戳。
///
/// 与 [`timestamp`] 互逆，`vigilrec-post` 的列表按文件名里的时间戳排序时用它。
/// 只接受**长度严格 15**、第 9 位是 `_`、其余全是 ASCII 数字的输入；
/// 月/日/时/分/秒越界由 `chrono` 拒（`20241301` 解析失败返 `None`，
/// 不会被当成某个未来日期悄悄接受）。
pub fn parse_timestamp(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    if b.len() != 15
        || b[8] != b'_'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit())
    {
        return None;
    }
    use chrono::Local;
    let date = &raw[..8];
    let time = &raw[9..];
    let joined = format!("{date}{time}");
    let dt = chrono::NaiveDateTime::parse_from_str(&joined, "%Y%m%d%H%M%S").ok()?;
    Some(dt.and_local_timezone(Local).single()?.timestamp_millis())
}

/// 毫秒 → 本地 `(年, 月, 日, 时, 分, 秒)`。
///
/// 用 `chrono::Local` 而不是自算：本地时区偏移要读 `TZ`/`/etc/localtime`，
/// 自实现（`localtime_r` 需 unsafe，workspace 禁 unsafe）或用 UTC 会让
/// 「12 点的直播」落到前一天的目录里。
fn civil(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    use chrono::{Local, TimeZone};
    let Some(dt) = Local.timestamp_millis_opt(ms).single() else {
        return (1970, 1, 1, 0, 0, 0);
    };
    use chrono::{Datelike, Timelike};
    (
        dt.year() as i64,
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 天数（1970-01-01 起）→ `(年, 月, 日)`，Howard Hinnant `civil_from_days`。
    ///
    /// 生产路径走 `chrono`，这里保留一份独立实现当对照，防止日期口径被悄悄改掉。
    fn civil_from_days(days: i64) -> (i64, u32, u32) {
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    fn out_cfg(staging: &str, archive: &str, container: &str) -> OutputConfig {
        OutputConfig {
            staging: staging.into(),
            archive: archive.into(),
            container: container.into(),
            ..OutputConfig::default()
        }
    }

    fn layout() -> Layout {
        Layout::new(
            &out_cfg("/data/staging", "/data/archive", "mp4"),
            "{platform}/{host}/{date}/{host}_{date}_{time}.mp4",
            "/data",
        )
    }

    #[test]
    fn session_paths_share_one_timestamp() {
        let l = layout();
        let ms = 1_790_000_000_000;
        let p = l.session("stripchat", "alice", ms, Some(3));
        assert_eq!(
            p.dir,
            PathBuf::from(format!("/data/staging/stripchat/alice/{}", date_dir(ms)))
        );
        let stem = session_stem("alice", ms, Some(3));
        assert_eq!(p.media, p.dir.join(format!("{stem}.mp4")));
        assert_eq!(p.index, p.dir.join(format!("{stem}.idx")));
        assert!(stem.ends_with("-P03"), "part 两位补零: {stem}");
        assert_eq!(p.ext(), "mp4");
    }

    #[test]
    fn single_part_uses_default_template() {
        // 默认 staging 模板＝`{platform}/{host}/{date}/{host}_{date}_{time}`，
        // 与 archive 的 file_template 风格一致（多级目录、无 seq 后缀）。
        let l = layout();
        let p = l.session_single("douyin", "bob", 1_790_000_000_000, 42);
        // dir 为多级：staging/douyin/bob/<date>/
        assert!(p.dir.ends_with("douyin/bob/20260921"), "{:?}", p.dir);
        let name = p.media.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "bob_20260921_221320.mp4", "{name}");
        assert!(p
            .index
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("bob_20260921_221320.idx"));
    }

    #[test]
    fn single_part_container_override_keeps_container() {
        // HLS 经典 TS 分片单片：容器后缀 `ts` 不丢（默认模板不含 seq）。
        let l = layout();
        let p = l.session_single_with("generic", "bob", 1_790_000_000_000, 7, "ts");
        let name = p.media.file_name().unwrap().to_str().unwrap();
        assert!(name.ends_with(".ts"), "{name}");
        assert!(p
            .index
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".idx"));
    }

    #[test]
    fn custom_staging_template_renders_multilevel_dir() {
        // 自定义 staging 模板可带多级目录（与 file_template 同风格）。
        let l = Layout::new(&out_cfg("/s", "/a", "mp4"), "{host}.mp4", "/data")
            .with_staging_template("{platform}/{date}");
        // 模板末段是日期目录而非文件名时，文件名取末段——这是异常用法，
        // 但渲染仍应安全落到 staging 下、不 panic。
        let p = l.session_single_with("stripchat", "alice", 1_790_000_000_000, 5, "mp4");
        let s = p.media.to_string_lossy().to_string();
        assert!(s.starts_with("/s/stripchat/"), "{s}");
        assert!(s.ends_with(".mp4"), "{s}");
    }

    #[test]
    fn custom_staging_template_renders_vars() {
        // 自定义 staging 模板：`{platform}`/`{host}`/`{date}`/`{seq}` 全部生效。
        let l = Layout::new(&out_cfg("/s", "/a", "mp4"), "{host}.mp4", "/data")
            .with_staging_template("{platform}-{host}-{date}-{seq}");
        let p = l.session_single_with("stripchat", "alice", 1_790_000_000_000, 5, "mp4");
        let name = p.media.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "stripchat-alice-20260921-000005.mp4", "{name}");
    }

    #[test]
    fn empty_staging_template_falls_back_to_default() {
        // 空模板回落默认（多级目录 + `<host>_<date>_<time>` 文件名）。
        let l = Layout::new(&out_cfg("/s", "/a", "mp4"), "{host}.mp4", "/data")
            .with_staging_template("   ");
        let p = l.session_single_with("douyin", "bob", 1_790_000_000_000, 42, "mp4");
        let name = p.media.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, "bob_20260921_221320.mp4", "{name}");
        assert!(p.dir.ends_with("douyin/bob/20260921"), "{:?}", p.dir);
    }

    #[test]
    fn split_part_starts_at_p01() {
        // 文档 §18 表：切分从 `-P01` 起。
        let stem = session_stem("alice", 1_790_000_000_000, Some(1));
        assert!(stem.ends_with("-P01"), "{stem}");
        let stem2 = session_stem("alice", 1_790_000_000_000, Some(2));
        assert!(stem2.ends_with("-P02"), "{stem2}");
    }

    #[test]
    fn no_part_has_no_suffix() {
        let stem = session_stem("alice", 1_790_000_000_000, None);
        assert!(!stem.contains("-P"), "{stem}");
    }

    #[test]
    fn host_traversal_is_neutralised() {
        let l = layout();
        let p = l.session("stripchat", "../../etc/passwd", 1_790_000_000_000, None);
        let s = p.media.to_string_lossy().to_string();
        assert!(!s.contains(".."), "{s}");
        assert!(!s.contains("/etc/"), "{s}");
    }

    #[test]
    fn sanitize_keeps_unicode_and_strips_separators() {
        assert_eq!(sanitize_component("小美_A/B"), "小美_A_B");
        assert_eq!(sanitize_component("a:b*c?"), "a_b_c_");
        assert_eq!(sanitize_component("  ..  "), "unknown");
        assert_eq!(sanitize_component(""), "unknown");
        assert_eq!(sanitize_component("con"), "con_");
    }

    #[test]
    fn sanitize_limits_length() {
        let long = "а".repeat(200);
        let s = sanitize_component(&long);
        assert_eq!(s.chars().count(), 64);
    }

    #[test]
    fn archive_template_renders_vars() {
        let l = layout();
        let ms = 1_790_000_000_000;
        let vars = TemplateVars {
            platform: "stripchat",
            host: "alice",
            started_ms: ms,
        };
        let p = l.archive_path(&vars);
        let s = p.to_string_lossy().to_string();
        assert!(s.starts_with("/data/archive/stripchat/alice/"), "{s}");
        assert!(
            s.ends_with(&format!("alice_{}_{}.mp4", vars.date(), vars.time())),
            "{s}"
        );
    }

    #[test]
    fn archive_template_site_is_platform_alias() {
        // `{site}` 是 `{platform}` 的别名（兼容 config.yml 默认写法，避免渲染成字面量）。
        let vars = TemplateVars {
            platform: "stripchat",
            host: "alice",
            started_ms: 1_790_000_000_000,
        };
        let a = render_template("{site}/{host}.mp4", &vars);
        let b = render_template("{platform}/{host}.mp4", &vars);
        assert_eq!(a, b, "site={a} platform={b}");
        assert!(a.starts_with("stripchat/"), "{a}");
    }

    #[test]
    fn archive_template_unknown_var_is_kept() {
        let out = render_template(
            "{platform}/{host}/{nope}.mp4",
            &TemplateVars {
                platform: "p",
                host: "h",
                started_ms: 0,
            },
        );
        assert_eq!(out, "p/h/{nope}.mp4");
    }

    #[test]
    fn archive_template_cannot_escape_root() {
        let l = Layout::new(
            &out_cfg("/data/staging", "/data/archive", "mp4"),
            "{host}/x.mp4",
            "/data",
        );
        let p = l.archive_path(&TemplateVars {
            platform: "p",
            host: "../../../etc",
            started_ms: 0,
        });
        let s = p.to_string_lossy().to_string();
        assert!(s.starts_with("/data/archive/"), "{s}");
        assert!(!s.contains(".."), "{s}");
    }

    #[test]
    fn archive_without_extension_gets_filename() {
        let l = Layout::new(
            &out_cfg("/data/staging", "/data/archive", "mp4"),
            "{platform}/{host}",
            "/data",
        );
        let p = l.archive_path(&TemplateVars {
            platform: "p",
            host: "h",
            started_ms: 0,
        });
        assert_eq!(p, PathBuf::from("/data/archive/p/h/h.mp4"));
    }

    #[test]
    fn archive_extension_follows_real_container() {
        // 模板硬写了 `.mp4`，但换封装失败保留了 TS 原容器：后缀必须跟着
        // 真实字节走，否则播放器按 `.mp4` 选解复用器直接打不开。
        let l = Layout::new(
            &out_cfg("/data/staging", "/data/archive", "mp4"),
            "{platform}/{host}.mp4",
            "/data",
        );
        let p = l.archive_path_as(
            &TemplateVars {
                platform: "p",
                host: "h",
                started_ms: 0,
            },
            "ts",
        );
        assert_eq!(p, PathBuf::from("/data/archive/p/h.ts"));
    }

    #[test]
    fn archive_extension_is_not_doubled() {
        let l = Layout::new(
            &out_cfg("/data/staging", "/data/archive", "mp4"),
            "{platform}/{host}.flv",
            "/data",
        );
        let p = l.archive_path_as(
            &TemplateVars {
                platform: "p",
                host: "h",
                started_ms: 0,
            },
            "FLV",
        );
        assert_eq!(p, PathBuf::from("/data/archive/p/h.flv"));
    }

    #[test]
    fn container_falls_back_to_mp4() {
        let l = Layout::new(&out_cfg("/s", "/a", "ts"), "{host}.mp4", "/data");
        assert_eq!(l.container(), "mp4", "未知容器回落 mp4");
        let l = Layout::new(&out_cfg("/s", "/a", "FLV"), "{host}.flv", "/data");
        assert_eq!(l.container(), "flv", "大小写归一");
    }

    #[test]
    fn damaged_is_sibling_of_staging() {
        let l = layout();
        // 与 staging 并列：`/data/staging` → `/data/damaged`，不再嵌在 staging 下。
        assert_eq!(l.damaged(), Path::new("/data/damaged"));
        assert_eq!(l.state_db(), PathBuf::from("/data/state/VigilRec.redb"));
        assert_eq!(l.secrets_dir(), PathBuf::from("/data/secrets"));
    }

    #[test]
    fn empty_paths_fall_back_to_defaults() {
        let l = Layout::new(&out_cfg("  ", "", "mp4"), "{host}.mp4", "  ");
        assert_eq!(l.staging(), Path::new("./media/staging"));
        assert_eq!(l.archive(), Path::new("./media/archive"));
        assert_eq!(l.data_dir(), Path::new("./data"));
    }

    #[test]
    fn temp_beside_is_hidden_and_unique_per_pid() {
        let p = Layout::temp_beside(Path::new("/data/a/b.mp4"), "copy");
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".tmp-"), "{name}");
        assert!(name.contains(&std::process::id().to_string()), "{name}");
        assert!(name.ends_with("b.mp4"), "{name}");
        assert_eq!(p.parent().unwrap(), Path::new("/data/a"));
    }

    #[test]
    fn temp_dir_beside_is_hidden_and_marks_workdir() {
        let p = Layout::temp_dir_beside(Path::new("/data/a/b.flv"), "merge");
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".tmp-"), "{name}");
        assert!(name.contains(&std::process::id().to_string()), "{name}");
        assert!(!name.contains(".flv"), "目录名不能带视频扩展名：{name}");
        assert!(name.ends_with("-work"), "{name}");
        assert_eq!(p.parent().unwrap(), Path::new("/data/a"));
    }

    #[test]
    fn civil_epoch_and_known_instant() {
        // 1970-01-01T00:00:00Z，本地时区可能非 UTC，只断言 UTC+0 下成立的分支
        let (y, m, d) = civil_from_days(0);
        assert_eq!((y, m, d), (1970, 1, 1));
        // 2026-12-04 是第 20791 天
        let (y, m, d) = civil_from_days(20_791);
        assert_eq!((y, m, d), (2026, 12, 4));
    }

    #[test]
    fn timestamp_shape_is_fixed_width() {
        let ts = timestamp(1_790_000_000_000);
        assert_eq!(ts.len(), 15, "{ts}");
        assert_eq!(ts.as_bytes()[8], b'_');
        assert!(ts[..8].chars().all(|c| c.is_ascii_digit()));
        assert_eq!(date_dir(1_790_000_000_000), ts[..8]);
    }

    #[test]
    fn parse_timestamp_roundtrips_with_timestamp() {
        let ms = 1_790_000_000_000;
        let ts = timestamp(ms);
        assert_eq!(parse_timestamp(&ts), Some(ms));
    }

    #[test]
    fn parse_timestamp_rejects_bad_shapes() {
        assert!(parse_timestamp("20240101_120000").is_some()); // 合法形状
        assert_eq!(parse_timestamp("20240101120000"), None); // 无下划线
        assert_eq!(parse_timestamp("2024-01-01_1200"), None); // 长度不对
        assert_eq!(parse_timestamp("20240101-120000"), None); // 分隔符不对
        assert_eq!(parse_timestamp("20241301_120000"), None); // 13 月
        assert_eq!(parse_timestamp("20240101_250000"), None); // 25 点
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("abcd0101_120000"), None);
    }

    #[test]
    fn with_roots_moves_staging_and_damaged() {
        // 域隔离落盘：换 staging 必须连 damaged 一起换，否则坏产物写回另一个域。
        let out = OutputConfig {
            staging: "./media/staging".into(),
            archive: "./media/archive".into(),
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data")
            .with_roots("/mnt/nsfw/staging", "/mnt/nsfw/archive");
        assert_eq!(l.staging, PathBuf::from("/mnt/nsfw/staging"));
        assert_eq!(l.archive, PathBuf::from("/mnt/nsfw/archive"));
        assert_eq!(l.damaged(), PathBuf::from("/mnt/nsfw/damaged"));
    }

    #[test]
    fn with_roots_blank_keeps_global() {
        // 空串 = 该域没配独立根，沿用全局（不能变成相对路径 ""）。
        let out = OutputConfig {
            staging: "./media/staging".into(),
            archive: "./media/archive".into(),
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data").with_roots("  ", "");
        assert_eq!(l.staging, PathBuf::from("./media/staging"));
        assert_eq!(l.archive, PathBuf::from("./media/archive"));
    }

    #[test]
    fn with_roots_only_staging_keeps_archive() {
        let out = OutputConfig {
            staging: "./s".into(),
            archive: "./a".into(),
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data").with_roots("/mnt/s2", "");
        assert_eq!(l.staging, PathBuf::from("/mnt/s2"));
        assert_eq!(l.archive, PathBuf::from("./a"));
    }

    #[test]
    fn multi_staging_roots_hash_is_sticky_and_spreads() {
        let out = OutputConfig {
            staging: "/ignored".into(),
            staging_roots: vec!["/mnt/d1".into(), "/mnt/d2".into(), "/mnt/d3".into()],
            archive: "/a".into(),
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data");
        assert_eq!(l.staging_roots().len(), 3);
        assert_eq!(l.staging(), Path::new("/mnt/d1"), "首根即兼容入口");

        // 同一房间跨调用必须落在同一根（recover/janitor 的引用判断依赖它）。
        let a = l.session_single("stripchat", "alice", 1_790_000_000_000, 0);
        let b = l.session_single("stripchat", "alice", 5_000_000_000_000, 0);
        assert_eq!(
            l.staging_root_of(&a.media),
            l.staging_root_of(&b.media),
            "同一房间必须粘在同一根"
        );

        // 多房间应分散到多个根，不能全挤在首根。
        let mut used = std::collections::BTreeSet::new();
        for host in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            let p = l.session_single("stripchat", host, 0, 0);
            used.insert(l.staging_root_of(&p.media).to_path_buf());
        }
        assert!(used.len() >= 2, "哈希分流失效：{used:?}");
    }

    #[test]
    fn with_roots_collapses_multi_root_layout() {
        // 域/平台显式给根时是单根语义，不能再被全局多根哈希分流。
        let out = OutputConfig {
            staging_roots: vec!["/d1".into(), "/d2".into()],
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data").with_roots("/nsfw/staging", "");
        assert_eq!(l.staging_roots().len(), 1);
        assert_eq!(l.staging_roots()[0], PathBuf::from("/nsfw/staging"));
        assert!(l.session_dir("p", "h", 0).starts_with("/nsfw/staging"));
    }

    #[test]
    fn damaged_of_follows_root_of_path() {
        let out = OutputConfig {
            staging_roots: vec!["/mnt/d1/staging".into(), "/mnt/d2/staging".into()],
            ..Default::default()
        };
        let l = Layout::new(&out, "{platform}/{host}", "./data");
        assert_eq!(
            l.damaged_of(Path::new("/mnt/d2/staging/p/h/20260101/x.mp4")),
            PathBuf::from("/mnt/d2/damaged")
        );
    }

    #[test]
    fn restamp_replaces_embedded_datetime_only() {
        // 续录 part 的文件名要换成**自己的**开录时刻，host 前缀与自定义后缀保留。
        let base = "小奶糖_20261206_085934";
        let ms = parse_timestamp("20261206_090512").unwrap();
        assert_eq!(restamp_stem(base, ms).unwrap(), "小奶糖_20261206_090512");
        assert_eq!(
            restamp_stem("alice_20260101_120000_custom", ms).unwrap(),
            "alice_20261206_090512_custom"
        );
        // 没有时间戳 → 交给调用方回落。
        assert!(restamp_stem("alice_live", ms).is_none());
    }

    #[test]
    fn promote_part0_renames_media_and_index_once() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("alice_20260101_120000.ts");
        let index = media.with_extension("idx");
        std::fs::write(&media, b"x").unwrap();
        std::fs::write(&index, b"i").unwrap();
        let (m, i) = promote_part0_files(&media, &index);
        assert_eq!(m, dir.path().join("alice_20260101_120000-P01.ts"));
        assert_eq!(i, m.with_extension("idx"));
        assert!(m.exists() && i.exists());
        assert!(!media.exists() && !index.exists());
        // 已经是 -P01 → 原样返回，不再加后缀。
        let (m2, i2) = promote_part0_files(&m, &i);
        assert_eq!((m2, i2), (m.clone(), i.clone()));
    }
}
