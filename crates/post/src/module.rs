//! 外部后处理模块协议（`docs/2-分层设计/14-L5后处理层.md` §10.1，台账 P-1）。
//!
//! 每个后处理节点是一个**独立可执行文件**，进程级隔离：崩了不拖垮主程序、可用任意
//! 语言写、可热插拔。主程序靠两件事驱动它：
//!
//! 1. **`--describe` 自描述**：模块启动带 `--describe` 打印一份 [`ModuleInfo`] JSON，
//!    主程序据此构建 UI 表单、校验连线端口类型、判断能否复用。
//! 2. **stdin/stdout 行协议**：stdin 一次性写 [`ModuleInput`] JSON；stdout 逐行流式吐
//!    `PROGRESS:d/t` / `STATUS:msg`，末行是 [`ModuleOutput`] JSON。
//!
//! 本模块只做**纯解析与校验**（不拉起进程，那是 [`crate::runner`] 的事），因此可以
//! 在单测里逐字节验证协议细节。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use vigilrec_state::PpExecCode;

/// 媒体包分隔符：一个 `MediaBundle` 字符串里「视频路径\n图片路径」。
///
/// 用 `\n` 而不是 `|`/`;` 之类：路径里出现竖线或分号完全合法，换行在 POSIX 与
/// Windows 文件名里都不可能出现，这是唯一安全的分隔符。
pub const BUNDLE_SEP: char = '\n';

/// 内置节点前缀。
pub const BUILTIN_PREFIX: &str = "__builtin__";

/// 默认单入单出端口类型（`--describe` 未声明时兜底）。
pub const DEFAULT_PORT_TYPE: PortType = PortType::AnyFile;

/// 描述端口类型（§10.1 六型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PortType {
    /// 分片目录（`segment_merge` 的输入）。
    #[serde(alias = "session_dir", alias = "Sessiondir")]
    SessionDir,
    /// 单个视频文件。
    #[serde(alias = "video_file")]
    VideoFile,
    /// 单张图片。
    #[serde(alias = "image_file")]
    ImageFile,
    /// 视频 + 图片的打包字符串（[`BUNDLE_SEP`] 分隔）。
    #[serde(alias = "media_bundle")]
    MediaBundle,
    /// 任意文件。
    #[serde(alias = "any_file")]
    AnyFile,
    /// 任意目录。
    #[serde(alias = "any_dir")]
    AnyDir,
}

impl PortType {
    /// 稳定字符串（写进 UI/日志/API）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionDir => "SessionDir",
            Self::VideoFile => "VideoFile",
            Self::ImageFile => "ImageFile",
            Self::MediaBundle => "MediaBundle",
            Self::AnyFile => "AnyFile",
            Self::AnyDir => "AnyDir",
        }
    }

    /// 是否文件类（可塞进 `AnyFile`）。
    pub const fn is_file(self) -> bool {
        matches!(
            self,
            Self::VideoFile | Self::ImageFile | Self::MediaBundle | Self::AnyFile
        )
    }

    /// 上游端口 `self` 能否连到下游端口 `other`。
    ///
    /// 规则（§10.1）：同型可连；`VideoFile`/`ImageFile`/`MediaBundle` → `AnyFile` 可连；
    /// `SessionDir` → `AnyDir` 可连；其余不兼容。**在配置期就挡住类型错误的连线**，
    /// 而不是等运行到那一节点才报错——后者会白跑前面所有节点。
    pub const fn is_compatible_with(self, other: Self) -> bool {
        if matches!(
            (self, other),
            (Self::SessionDir, Self::SessionDir)
                | (Self::VideoFile, Self::VideoFile)
                | (Self::ImageFile, Self::ImageFile)
                | (Self::MediaBundle, Self::MediaBundle)
                | (Self::AnyFile, Self::AnyFile)
                | (Self::AnyDir, Self::AnyDir)
        ) {
            return true;
        }
        matches!(
            (self, other),
            (
                Self::VideoFile | Self::ImageFile | Self::MediaBundle,
                Self::AnyFile
            ) | (Self::SessionDir, Self::AnyDir)
        )
    }
}

/// 一个参数的声明（前端据此渲染表单）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamDef {
    pub key: String,
    #[serde(default)]
    pub label: String,
    /// 控件类型：`text` / `number` / `bool` / `select` / `path` 等，由前端解释。
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub default: serde_json::Value,
    /// `select` 的候选值。
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub min: Option<f64>,
    /// **`-1` 特指「动态上限 = 逻辑核数」**，前端从 `/api/system-info` 替换。
    #[serde(default)]
    pub max: Option<f64>,
}

impl ParamDef {
    /// `max == -1` 时返回 `None` 表示「动态上限」，否则给固定值。
    pub fn fixed_max(&self) -> Option<f64> {
        match self.max {
            Some(m) if m >= 0.0 => Some(m),
            _ => None,
        }
    }

    /// 是否「动态上限」参数。
    pub fn is_dynamic_max(&self) -> bool {
        matches!(self.max, Some(m) if m < 0.0)
    }
}

/// 模块的本地化文案。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModuleLocale {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// `--describe` 的输出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// 未声明时兜底单入（[`DEFAULT_PORT_TYPE`]）。
    #[serde(default)]
    pub input_types: Vec<PortType>,
    /// 未声明时兜底单出（[`DEFAULT_PORT_TYPE`]）。
    #[serde(default)]
    pub output_types: Vec<PortType>,
    #[serde(default)]
    pub params: Vec<ParamDef>,
    /// `语言 → 文案`，缺省回退简体中文（即 `name`/`description` 本身）。
    #[serde(default)]
    pub i18n: BTreeMap<String, ModuleLocale>,
    /// 官方模块（前端打标）。
    #[serde(default)]
    pub official: bool,
    /// 可在同一 pipeline 里放多次（用 `node_id` 区分实例）。
    #[serde(default)]
    pub reusable: bool,
}

impl ModuleInfo {
    /// 补默认端口：`--describe` 什么都没声明时按「单入单出 AnyFile」处理。
    ///
    /// **必须补而不是留空**：空 `input_types` 会让连线兼容检查恒失败，模块永远
    /// 连不上；而绝大多数小工具（转码、抽封面）本来就是单入单出。
    pub fn with_default_ports(mut self) -> Self {
        if self.input_types.is_empty() {
            self.input_types.push(DEFAULT_PORT_TYPE);
        }
        if self.output_types.is_empty() {
            self.output_types.push(DEFAULT_PORT_TYPE);
        }
        self
    }

    /// 是否内置节点（后端直接跑，不落盘）。
    pub fn is_builtin(&self) -> bool {
        self.id.starts_with(BUILTIN_PREFIX)
    }

    /// 按语言取显示名，缺语言回退默认 `name`。
    pub fn display_name(&self, lang: &str) -> &str {
        self.i18n
            .get(lang)
            .map(|l| l.name.as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.name)
    }

    /// 按语言取描述，缺语言回退默认 `description`。
    pub fn display_description(&self, lang: &str) -> &str {
        self.i18n
            .get(lang)
            .map(|l| l.description.as_str())
            .filter(|d| !d.is_empty())
            .unwrap_or(&self.description)
    }

    /// 取某个输入端口类型（越界给 `AnyFile`）。
    pub fn input_type(&self, port: usize) -> PortType {
        self.input_types
            .get(port)
            .copied()
            .unwrap_or(DEFAULT_PORT_TYPE)
    }

    /// 取某个输出端口类型（越界给 `AnyFile`）。
    pub fn output_type(&self, port: usize) -> PortType {
        self.output_types
            .get(port)
            .copied()
            .unwrap_or(DEFAULT_PORT_TYPE)
    }
}

/// 节点运行时上下文里的录制信息。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordingContext {
    #[serde(default)]
    pub video_path: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub username: String,
}

/// 写进模块 stdin 的输入 JSON。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleInput {
    /// 各输入端口的路径，按端口索引顺序。
    pub inputs: Vec<String>,
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    /// 模块可执行文件所在目录（模块找自己附带的资源用）。
    #[serde(default)]
    pub exe_dir: String,
    /// 本节点允许使用的临时盘配额（MB）。
    #[serde(default)]
    pub max_tmp_mb: u64,
    #[serde(default)]
    pub recording: RecordingContext,
}

impl ModuleInput {
    /// 新建，其余字段走默认。
    pub fn new(inputs: Vec<String>) -> Self {
        Self {
            inputs,
            params: BTreeMap::new(),
            exe_dir: String::new(),
            max_tmp_mb: 0,
            recording: RecordingContext::default(),
        }
    }
}

/// 模块 stdout 末行的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleOutput {
    pub code: PpExecCode,
    #[serde(default)]
    pub message: Option<String>,
    /// `None` 或空数组都表示「在此终止」。
    #[serde(default)]
    pub outputs: Option<Vec<String>>,
}

impl ModuleOutput {
    /// 归一结果码。
    ///
    /// **`ok` 但 outputs 为空要降级成 `done`**：模块声明「成功且有输出」却什么都没给，
    /// 下游拿不到输入，继续往下跑只会一路空转；降成 `done` 就是「流在这里正常终止」。
    pub fn normalized(mut self) -> Self {
        let empty = self.outputs.as_ref().map(|o| o.is_empty()).unwrap_or(true);
        if self.code == PpExecCode::Ok && empty {
            self.code = PpExecCode::Done;
        }
        self
    }

    /// 有效输出路径（空/缺失给空切片）。
    pub fn output_paths(&self) -> &[String] {
        self.outputs.as_deref().unwrap_or(&[])
    }
}

/// stdout 的一行解析结果。
#[derive(Debug, Clone, PartialEq)]
pub enum StdoutEvent {
    /// `PROGRESS:{done}/{total}`。
    Progress { done: u64, total: u64 },
    /// `STATUS:消息`。
    Status(String),
    /// 末行结果 JSON。
    Final(ModuleOutput),
    /// 其它非空行，当日志。
    Log(String),
}

/// 解析一行 stdout。
///
/// 返回 `None` 表示空行（调用方直接跳过，不要当日志刷屏）。
pub fn parse_stdout_line(line: &str) -> Option<StdoutEvent> {
    let line = line.trim_end_matches(['\r', '\n']);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("PROGRESS:") {
        if let Some((done, total)) = parse_progress(rest) {
            return Some(StdoutEvent::Progress { done, total });
        }
        // 进度行格式坏了也不该当最终结果，落成日志便于排查
        return Some(StdoutEvent::Log(line.to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("STATUS:") {
        return Some(StdoutEvent::Status(rest.trim().to_string()));
    }
    if trimmed.starts_with('{') {
        // 末行 JSON：解析失败要保留原文当日志——模块 bug 时的唯一线索
        return match serde_json::from_str::<ModuleOutput>(trimmed) {
            Ok(out) => Some(StdoutEvent::Final(out.normalized())),
            Err(_) => Some(StdoutEvent::Log(line.to_string())),
        };
    }
    Some(StdoutEvent::Log(line.to_string()))
}

/// 解析 `{done}/{total}`。
fn parse_progress(raw: &str) -> Option<(u64, u64)> {
    let (d, t) = raw.split_once('/')?;
    let done = d.trim().parse::<u64>().ok()?;
    let total = t.trim().parse::<u64>().ok()?;
    if total == 0 {
        // total=0 无法算比例，按 0/0 处理会让上层除零
        return None;
    }
    Some((done.min(total), total))
}

/// 把视频路径与（可选的）图片路径打包成 `MediaBundle` 字符串。
pub fn pack_bundle(video: &str, image: Option<&str>) -> String {
    match image {
        Some(img) if !img.is_empty() => format!("{video}{BUNDLE_SEP}{img}"),
        _ => video.to_string(),
    }
}

/// 拆开 `MediaBundle`：`(视频, 图片)`。
pub fn unpack_bundle(raw: &str) -> (String, Option<String>) {
    match raw.split_once(BUNDLE_SEP) {
        Some((v, i)) if !i.is_empty() => (v.to_string(), Some(i.to_string())),
        Some((v, _)) => (v.to_string(), None),
        None => (raw.to_string(), None),
    }
}

/// 语义化版本比较（点号逐段数字比）。
///
/// 非数字段按 0 处理、空版本 = `0.0.0` 最低——模块目录里混进 `foo-bar` 这种手放
/// 文件时不能让它压过正常版本。
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let pa = version_parts(a);
    let pb = version_parts(b);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

fn version_parts(v: &str) -> Vec<u64> {
    let v = v.trim();
    if v.is_empty() {
        return vec![0];
    }
    v.split('.')
        .map(|s| s.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

/// 模块文件名格式门：`{name}-{platform}-{version}[.exe]`，stem 必须含 ≥2 个 `-`。
///
/// 防的是「用户手放了一个裸二进制进 modules/」——文件名不合规就不执行，
/// 免得把随便一个可执行文件当模块拉起来。
pub fn has_valid_module_filename(path: &Path) -> bool {
    let Some(stem) = module_stem(path) else {
        return false;
    };
    stem.matches('-').count() >= 2
}

/// 去掉 `.exe` 后的文件名。
///
/// **不能用 `Path::file_stem()`**：`cover-linux-x86_64-1.2.3` 会被它当成
/// 「扩展名 `.3`」截成 `cover-linux-x86_64-1.2`，版本号就少一段（与
/// `crates/state/src/meta.rs` 的 `recording_stem` 同一个坑）。
fn module_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".exe") {
        // 用 lower 的长度定位，避免原串大小写导致切片位置错
        return name.get(..stripped.len());
    }
    Some(name)
}

/// 已知平台标识（§10.2b 六种）。
pub const KNOWN_PLATFORMS: [&str; 6] = [
    "windows-x86_64",
    "windows-aarch64",
    "linux-x86_64",
    "linux-aarch64",
    "darwin-x86_64",
    "darwin-aarch64",
];

/// 从 `{name}-{platform}-{version}` 里取版本段（最后一段）。
pub fn version_from_filename(path: &Path) -> Option<String> {
    let stem = module_stem(path)?;
    let idx = stem.rfind('-')?;
    let version = &stem[idx + 1..];
    if version.is_empty() {
        return None;
    }
    Some(version.to_string())
}

/// 从 `{name}-{platform}-{version}` 里取模块名段。
///
/// **平台段自身含 `-`**（`linux-x86_64`），所以不能简单按 `-` 反向切两刀——那样
/// `my-cover-linux-x86_64-1.2.3` 会切出 `my-cover-linux`。先剥版本、再按已知平台
/// 表剥平台，剩下的才是名字。
pub fn name_from_filename(path: &Path) -> Option<String> {
    let stem = module_stem(path)?;
    let idx = stem.rfind('-')?;
    let head = &stem[..idx];
    for p in KNOWN_PLATFORMS {
        if let Some(name) = head.strip_suffix(p) {
            let name = name.strip_suffix('-').unwrap_or(name);
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    // 未知平台：退回「剥掉最后一段当平台」
    let idx2 = head.rfind('-')?;
    let name = &head[..idx2];
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// 该文件是否可执行（Unix 看 0o111，Windows 看 `.exe`）。
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    }
}

/// 同 id 多版本时保留高版本，按 id 升序返回。
///
/// 目录遍历顺序不确定，`modules.find(id)` 若拿到旧版本会跑出一堆「已修复的 bug」。
pub fn dedupe_by_version(modules: Vec<ModuleInfo>) -> Vec<ModuleInfo> {
    let mut best: BTreeMap<String, ModuleInfo> = BTreeMap::new();
    for m in modules {
        match best.get(&m.id) {
            Some(cur) if compare_versions(&m.version, &cur.version).is_le() => {}
            _ => {
                best.insert(m.id.clone(), m);
            }
        }
    }
    best.into_values().collect()
}

/// 内置节点声明。
///
/// 内置节点与外部模块**同一接口**，画布上无差别放置。版本号留空：它们与 backend
/// 同编译产物、无法单独升级，前端据此不渲染版本徽章。
pub fn builtin_module_infos() -> Vec<ModuleInfo> {
    vec![
        ModuleInfo {
            id: format!("{BUILTIN_PREFIX}recording_input"),
            name: "录制输入".to_string(),
            version: String::new(),
            description: "虚拟录制输入节点，始终在画布上、不可删除".to_string(),
            input_types: Vec::new(),
            output_types: vec![PortType::SessionDir],
            params: Vec::new(),
            i18n: BTreeMap::new(),
            official: true,
            reusable: false,
        },
        ModuleInfo {
            id: format!("{BUILTIN_PREFIX}unpack"),
            name: "拆包".to_string(),
            version: String::new(),
            description: "把媒体包拆成视频与图片两路".to_string(),
            input_types: vec![PortType::MediaBundle],
            output_types: vec![PortType::VideoFile, PortType::ImageFile],
            params: Vec::new(),
            i18n: BTreeMap::new(),
            official: true,
            reusable: true,
        },
    ]
}

/// 内置录制输入节点的 id。
pub const BUILTIN_RECORDING_INPUT: &str = "__builtin__recording_input";

/// 内置拆包节点的 id。
pub const BUILTIN_UNPACK: &str = "__builtin__unpack";

/// 执行内置节点（不落盘、直接处理）。
///
/// - `recording_input`：把输入（录制目录/视频路径）原样作为 port0 `SessionDir` 输出。
/// - `unpack`：把 `MediaBundle` 拆成 `(video, image)`；无图片时**只输出 port0**，
///   下游 `ImageFile` 端口不触发（否则下游会拿空路径去开文件）。
pub fn run_builtin(id: &str, inputs: &[String]) -> Option<ModuleOutput> {
    match id {
        BUILTIN_RECORDING_INPUT => {
            let first = inputs.first().cloned().unwrap_or_default();
            if first.is_empty() {
                return Some(ModuleOutput {
                    code: PpExecCode::Done,
                    message: Some("没有录制输入".to_string()),
                    outputs: None,
                });
            }
            Some(ModuleOutput {
                code: PpExecCode::Ok,
                message: None,
                outputs: Some(vec![first]),
            })
        }
        BUILTIN_UNPACK => {
            let first = inputs.first()?;
            let (video, image) = unpack_bundle(first);
            let mut outputs = vec![video];
            if let Some(img) = image {
                outputs.push(img);
            }
            Some(ModuleOutput {
                code: PpExecCode::Ok,
                message: None,
                outputs: Some(outputs),
            })
        }
        _ => None,
    }
}

/// `--describe` 的参数名。
pub const DESCRIBE_FLAG: &str = "--describe";

/// 注入给模块的环境变量名：ffmpeg 可执行文件。
pub const ENV_FFMPEG: &str = "PP_FFMPEG";

/// 注入给模块的环境变量名：ffprobe 可执行文件。
pub const ENV_FFPROBE: &str = "PP_FFPROBE";

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn port_compatibility_matrix() {
        assert!(PortType::SessionDir.is_compatible_with(PortType::SessionDir));
        assert!(PortType::SessionDir.is_compatible_with(PortType::AnyDir));
        assert!(!PortType::SessionDir.is_compatible_with(PortType::AnyFile));
        assert!(PortType::VideoFile.is_compatible_with(PortType::AnyFile));
        assert!(PortType::ImageFile.is_compatible_with(PortType::AnyFile));
        assert!(PortType::MediaBundle.is_compatible_with(PortType::AnyFile));
        // 反向不成立：AnyFile 可能是音频，不能喂给只收视频的端口
        assert!(!PortType::AnyFile.is_compatible_with(PortType::VideoFile));
        assert!(!PortType::AnyDir.is_compatible_with(PortType::SessionDir));
        assert!(!PortType::VideoFile.is_compatible_with(PortType::ImageFile));
    }

    #[test]
    fn port_type_parsing_accepts_snake_case() {
        let t: PortType = serde_json::from_str("\"session_dir\"").unwrap();
        assert_eq!(t, PortType::SessionDir);
        let t: PortType = serde_json::from_str("\"MediaBundle\"").unwrap();
        assert_eq!(t, PortType::MediaBundle);
    }

    #[test]
    fn module_info_defaults_ports() {
        let info: ModuleInfo = serde_json::from_str(r#"{"id":"x"}"#).unwrap();
        assert!(info.input_types.is_empty());
        let info = info.with_default_ports();
        assert_eq!(info.input_types, vec![PortType::AnyFile]);
        assert_eq!(info.output_types, vec![PortType::AnyFile]);
    }

    #[test]
    fn module_info_parses_full_describe() {
        let raw = r#"{
            "id": "extract-cover",
            "name": "抽封面",
            "version": "1.2.0",
            "description": "抽一帧做封面",
            "input_types": ["VideoFile"],
            "output_types": ["ImageFile"],
            "params": [{"key":"at","label":"时间点","type":"number","default":1,"min":0,"max":-1}],
            "i18n": {"en": {"name":"Extract cover","description":"Grab a frame"}},
            "official": true,
            "reusable": true
        }"#;
        let info: ModuleInfo = serde_json::from_str(raw).unwrap();
        assert_eq!(info.id, "extract-cover");
        assert_eq!(info.input_type(0), PortType::VideoFile);
        assert_eq!(info.output_type(0), PortType::ImageFile);
        assert_eq!(info.display_name("en"), "Extract cover");
        assert_eq!(info.display_name("ja"), "抽封面");
        assert!(info.params[0].is_dynamic_max());
        assert_eq!(info.params[0].fixed_max(), None);
        assert!(info.reusable);
        assert!(!info.is_builtin());
    }

    #[test]
    fn param_max_negative_means_dynamic() {
        let p = ParamDef {
            key: "threads".into(),
            label: String::new(),
            kind: "number".into(),
            default: serde_json::json!(4),
            options: Vec::new(),
            min: Some(1.0),
            max: Some(-1.0),
        };
        assert!(p.is_dynamic_max());
        assert_eq!(p.fixed_max(), None);
        let fixed = ParamDef {
            max: Some(8.0),
            ..p.clone()
        };
        assert!(!fixed.is_dynamic_max());
        assert_eq!(fixed.fixed_max(), Some(8.0));
        let unbounded = ParamDef { max: None, ..p };
        assert!(!unbounded.is_dynamic_max());
        assert_eq!(unbounded.fixed_max(), None);
    }

    #[test]
    fn stdout_progress_and_status() {
        assert_eq!(
            parse_stdout_line("PROGRESS:3/10"),
            Some(StdoutEvent::Progress { done: 3, total: 10 })
        );
        // 超过总数要钳住，否则前端进度条溢出
        assert_eq!(
            parse_stdout_line("PROGRESS:12/10"),
            Some(StdoutEvent::Progress {
                done: 10,
                total: 10
            })
        );
        assert_eq!(
            parse_stdout_line("STATUS: 正在转码 "),
            Some(StdoutEvent::Status("正在转码".to_string()))
        );
        assert_eq!(parse_stdout_line("   "), None);
        assert_eq!(
            parse_stdout_line("随便一行日志"),
            Some(StdoutEvent::Log("随便一行日志".to_string()))
        );
    }

    #[test]
    fn stdout_zero_total_is_log_not_progress() {
        assert_eq!(
            parse_stdout_line("PROGRESS:0/0"),
            Some(StdoutEvent::Log("PROGRESS:0/0".to_string()))
        );
    }

    #[test]
    fn stdout_final_json_is_normalized() {
        let ev = parse_stdout_line(r#"{"code":"ok","outputs":[]}"#).unwrap();
        match ev {
            StdoutEvent::Final(out) => {
                assert_eq!(out.code, PpExecCode::Done);
                assert!(out.output_paths().is_empty());
            }
            other => panic!("expected final, got {other:?}"),
        }
        let ev = parse_stdout_line(r#"{"code":"ok","outputs":["/a.mp4"]}"#).unwrap();
        match ev {
            StdoutEvent::Final(out) => assert_eq!(out.code, PpExecCode::Ok),
            other => panic!("expected final, got {other:?}"),
        }
    }

    #[test]
    fn stdout_broken_json_falls_back_to_log() {
        let ev = parse_stdout_line(r#"{"code":"ok","#).unwrap();
        assert!(matches!(ev, StdoutEvent::Log(_)));
    }

    #[test]
    fn bundle_roundtrip() {
        assert_eq!(pack_bundle("/a.mp4", Some("/b.jpg")), "/a.mp4\n/b.jpg");
        assert_eq!(pack_bundle("/a.mp4", None), "/a.mp4");
        assert_eq!(pack_bundle("/a.mp4", Some("")), "/a.mp4");
        assert_eq!(
            unpack_bundle("/a.mp4\n/b.jpg"),
            ("/a.mp4".to_string(), Some("/b.jpg".to_string()))
        );
        assert_eq!(unpack_bundle("/a.mp4"), ("/a.mp4".to_string(), None));
        assert_eq!(
            unpack_bundle("/a.mp4\n"),
            ("/a.mp4".to_string(), None),
            "空图片段不该产出 Some(\"\")"
        );
    }

    #[test]
    fn version_comparison() {
        assert_eq!(compare_versions("1.2.0", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("", "0.0.1"), Ordering::Less);
        assert_eq!(compare_versions("2", "2.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("abc", "0.0.0"), Ordering::Equal);
    }

    #[test]
    fn dedupe_keeps_highest_version() {
        let mk = |id: &str, v: &str| ModuleInfo {
            id: id.to_string(),
            name: String::new(),
            version: v.to_string(),
            description: String::new(),
            input_types: Vec::new(),
            output_types: Vec::new(),
            params: Vec::new(),
            i18n: BTreeMap::new(),
            official: false,
            reusable: false,
        };
        let got = dedupe_by_version(vec![
            mk("a", "1.0.0"),
            mk("a", "1.2.0"),
            mk("b", "0.1.0"),
            mk("a", "1.1.0"),
        ]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "a");
        assert_eq!(got[0].version, "1.2.0");
        assert_eq!(got[1].id, "b");
    }

    #[test]
    fn module_filename_gate() {
        assert!(has_valid_module_filename(Path::new(
            "/m/cover-linux-x86_64-1.0.0"
        )));
        assert!(has_valid_module_filename(Path::new(
            "/m/cover-linux-x86_64-1.0.0.exe"
        )));
        // 裸二进制：不执行
        assert!(!has_valid_module_filename(Path::new("/m/cover")));
        assert!(!has_valid_module_filename(Path::new("/m/cover-linux")));
        assert_eq!(
            version_from_filename(Path::new("/m/cover-linux-x86_64-1.2.3")).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            name_from_filename(Path::new("/m/my-cover-linux-x86_64-1.2.3")).as_deref(),
            Some("my-cover")
        );
    }

    #[test]
    fn builtin_nodes_declared_and_run() {
        let infos = builtin_module_infos();
        assert_eq!(infos.len(), 2);
        assert!(infos.iter().all(ModuleInfo::is_builtin));
        let input = infos
            .iter()
            .find(|m| m.id == BUILTIN_RECORDING_INPUT)
            .unwrap();
        assert_eq!(input.output_types, vec![PortType::SessionDir]);
        assert!(!input.reusable);

        let out = run_builtin(BUILTIN_RECORDING_INPUT, &["/rec".to_string()]).unwrap();
        assert_eq!(out.code, PpExecCode::Ok);
        assert_eq!(out.output_paths(), ["/rec"]);

        let out = run_builtin(BUILTIN_RECORDING_INPUT, &[]).unwrap();
        assert_eq!(out.code, PpExecCode::Done, "无输入要终止而不是报错");

        let out = run_builtin(BUILTIN_UNPACK, &["/a.mp4\n/b.jpg".to_string()]).unwrap();
        assert_eq!(out.output_paths(), ["/a.mp4", "/b.jpg"]);

        let out = run_builtin(BUILTIN_UNPACK, &["/a.mp4".to_string()]).unwrap();
        assert_eq!(
            out.output_paths(),
            ["/a.mp4"],
            "无图片时不能输出空 port1，否则下游拿空路径去开文件"
        );

        assert!(run_builtin("unknown", &[]).is_none());
    }

    #[test]
    fn module_input_serializes_expected_shape() {
        let mut input = ModuleInput::new(vec!["/a.mp4".to_string()]);
        input.params.insert("at".into(), serde_json::json!(2));
        input.recording.video_path = "/a.mp4".into();
        let text = serde_json::to_string(&input).unwrap();
        assert!(text.contains("\"inputs\":[\"/a.mp4\"]"));
        assert!(text.contains("\"params\":{\"at\":2}"));
        assert!(text.contains("\"recording\":{"));
        let back: ModuleInput = serde_json::from_str(&text).unwrap();
        assert_eq!(back, input);
    }
}
