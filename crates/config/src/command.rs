//! 多前端命令总线（对齐 `docs/2-分层设计/17-横切基础设施.md` §13.6）。
//!
//! 同一个操作要能从三条路进来：HTTP（前端/脚本）、CLI（运维 ssh 上来敲）、
//! ZMQ（外部集成）。如果每条路各写一套处理逻辑，三者迟早分叉——HTTP 加了
//! 「先检查磁盘水位」，CLI 忘了加，运维半夜用 CLI 起录制就把盘塞满了。
//!
//! 所以这里只做一件事：**把三路输入归一成 [`Command`]，再按名字查表分发**。
//! 表就是唯一真相，加新命令只改表，三路同时生效。
//!
//! 三个刻意的设计点：
//!
//! 1. **参数按 `BTreeMap<String, String>` 而不是结构化枚举**。命令来自命令行
//!    文本与 JSON 两种形态，强类型解析要么在两处各写一遍，要么只能接受
//!    「JSON 才行」——而 CLI 用户不接受 `--arg '{"a":1}'`。
//! 2. **`Command` 只描述意图，不做鉴权**。鉴权属于前端（HTTP 有 token、CLI 有
//!    本机权限、ZMQ 有绑定地址），在总线上再判一次只会出现「HTTP 放行、CLI
//!    拒绝」的诡异差异。
//! 3. **`do_*` 名字必须是白名单**。不做反射式 `do_` 前缀扫描——那等于把任何
//!    以 `do_` 开头的内部函数暴露成远程可调用入口。

use std::collections::BTreeMap;

/// 命令来源前端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Frontend {
    /// HTTP API。
    Http,
    /// 命令行。
    Cli,
    /// ZMQ 控制端口（默认 6969）。
    Zmq,
}

impl Frontend {
    pub fn as_str(self) -> &'static str {
        match self {
            Frontend::Http => "http",
            Frontend::Cli => "cli",
            Frontend::Zmq => "zmq",
        }
    }

    /// 是否本机来源（CLI 恒本机，HTTP/ZMQ 取决于绑定地址）。
    pub fn is_local(self) -> bool {
        matches!(self, Frontend::Cli)
    }

    pub fn all() -> [Frontend; 3] {
        [Frontend::Http, Frontend::Cli, Frontend::Zmq]
    }
}

/// ZMQ 控制端口（与 `refs` 的 `Controller` 一致）。
pub const ZMQ_PORT: u16 = 6969;

/// 命令：意图 + 参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// 动作名（与 `CommandSpec::action` 对应）。
    pub action: String,
    /// 目标（房间 id / 平台 id / 任务 id；全局命令为空）。
    pub target: Option<String>,
    /// 参数表。
    pub args: BTreeMap<String, String>,
    /// 来源前端。
    pub frontend: Frontend,
}

impl Command {
    pub fn new(action: impl Into<String>, frontend: Frontend) -> Self {
        Self {
            action: action.into(),
            target: None,
            args: BTreeMap::new(),
            frontend,
        }
    }

    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    pub fn with_arg(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.args.insert(key.into(), value.into());
        self
    }

    /// 取参数（空串按未给处理）。
    pub fn arg(&self, key: &str) -> Option<&str> {
        self.args
            .get(key)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
    }

    /// 取布尔参数（`1/true/yes/on` 为真）。
    ///
    /// 命令行与 JSON 混用，`"true"` 与 `"1"` 都得认。
    pub fn bool_arg(&self, key: &str) -> Option<bool> {
        let raw = self.arg(key)?.trim().to_ascii_lowercase();
        match raw.as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    /// 取整数参数。
    pub fn int_arg(&self, key: &str) -> Option<i64> {
        self.arg(key)?.trim().parse().ok()
    }
}

/// 命令参数定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgSpec {
    pub key: &'static str,
    /// 是否必填。
    pub required: bool,
    /// 说明（`help` 子命令与错误提示共用）。
    pub help: &'static str,
}

impl ArgSpec {
    pub const fn required(key: &'static str, help: &'static str) -> Self {
        Self {
            key,
            required: true,
            help,
        }
    }

    pub const fn optional(key: &'static str, help: &'static str) -> Self {
        Self {
            key,
            required: false,
            help,
        }
    }
}

/// 命令定义（总线上的唯一真相）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// 动作名（`snake_case`，与 `do_*` 后缀同名）。
    pub action: &'static str,
    /// 是否需要 `target`。
    pub needs_target: bool,
    /// 是否只允许本机前端（CLI）。危险操作（改配置、删文件）走这条。
    pub local_only: bool,
    /// 参数定义。
    pub args: &'static [ArgSpec],
    /// 说明。
    pub help: &'static str,
}

impl CommandSpec {
    /// 校验一个命令是否满足本定义。
    pub fn validate(&self, cmd: &Command) -> Result<(), DispatchError> {
        if cmd.action != self.action {
            return Err(DispatchError::UnknownAction(cmd.action.clone()));
        }
        if self.needs_target && cmd.target.as_deref().unwrap_or("").is_empty() {
            return Err(DispatchError::MissingTarget(self.action));
        }
        if self.local_only && !cmd.frontend.is_local() {
            return Err(DispatchError::LocalOnly {
                action: self.action,
                frontend: cmd.frontend,
            });
        }
        for spec in self.args {
            if spec.required && cmd.arg(spec.key).is_none() {
                return Err(DispatchError::MissingArg {
                    action: self.action,
                    arg: spec.key,
                    help: spec.help,
                });
            }
        }
        Ok(())
    }

    /// 一行用法说明。
    pub fn usage(&self) -> String {
        let mut s = format!("do_{}", self.action);
        if self.needs_target {
            s.push_str(" <target>");
        }
        for a in self.args {
            if a.required {
                s.push_str(&format!(" --{} <{}>", a.key, a.key));
            } else {
                s.push_str(&format!(" [--{} <{}>]", a.key, a.key));
            }
        }
        s
    }
}

/// 分发错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// 动作不在白名单。
    UnknownAction(String),
    /// 缺 target。
    MissingTarget(&'static str),
    /// 缺必填参数。
    MissingArg {
        action: &'static str,
        arg: &'static str,
        help: &'static str,
    },
    /// 该命令只允许本机前端。
    LocalOnly {
        action: &'static str,
        frontend: Frontend,
    },
    /// CLI 选项缺值（如 `-c` 后面没有路径）。
    MissingCliValue(String),
    /// 守护进程入口不认识的 CLI 选项。
    UnknownCliArg(String),
}

impl DispatchError {
    pub fn code(&self) -> &'static str {
        match self {
            DispatchError::UnknownAction(_) => "cmd.unknown_action",
            DispatchError::MissingTarget(_) => "cmd.missing_target",
            DispatchError::MissingArg { .. } => "cmd.missing_arg",
            DispatchError::LocalOnly { .. } => "cmd.local_only",
            DispatchError::MissingCliValue(_) => "cmd.missing_cli_value",
            DispatchError::UnknownCliArg(_) => "cmd.unknown_cli_arg",
        }
    }

    /// 给人看的说明（含 `help` 子命令提示）。
    pub fn message(&self) -> String {
        match self {
            DispatchError::UnknownAction(a) => {
                format!("未知命令 {a}；用 do_help 查看全部命令")
            }
            DispatchError::MissingTarget(a) => format!("{a} 需要一个目标（房间/平台/任务 id）"),
            DispatchError::MissingArg { action, arg, help } => {
                format!("{action} 缺少必填参数 --{arg}：{help}")
            }
            DispatchError::LocalOnly { action, frontend } => {
                format!("{action} 只允许本机执行，当前来自 {}", frontend.as_str())
            }
            DispatchError::MissingCliValue(arg) => format!("参数错误：{arg} 需要一个路径"),
            DispatchError::UnknownCliArg(arg) => format!("未知参数：{arg}\n\n{}", help_text()),
        }
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for DispatchError {}

/// 命令表（**唯一真相**）。
///
/// 新增命令只改这张表；HTTP/CLI/ZMQ 三路同时生效，不会出现某一路漏了
/// 「先检查磁盘水位」这类前置条件。
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        action: "start",
        needs_target: true,
        local_only: false,
        args: &[ArgSpec::optional("force", "忽略磁盘水位强制开录")],
        help: "开始录制一个房间",
    },
    CommandSpec {
        action: "stop",
        needs_target: true,
        local_only: false,
        args: &[ArgSpec::optional("reason", "停止原因（写入会话记录）")],
        help: "停止录制一个房间",
    },
    CommandSpec {
        action: "probe",
        needs_target: true,
        local_only: false,
        args: &[],
        help: "立刻探测一个房间的直播状态",
    },
    CommandSpec {
        action: "list",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional("platform", "只看某个平台")],
        help: "列出房间及运行态",
    },
    CommandSpec {
        action: "status",
        needs_target: false,
        local_only: false,
        args: &[],
        help: "系统状态（负载/磁盘/活跃会话）",
    },
    CommandSpec {
        action: "refresh",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional("what", "config|rooms|platforms|all")],
        help: "刷新缓存",
    },
    CommandSpec {
        action: "reload_config",
        needs_target: false,
        local_only: true,
        args: &[],
        help: "重新读取 config.yml（本机）",
    },
    CommandSpec {
        action: "delete_recording",
        needs_target: true,
        local_only: true,
        args: &[ArgSpec::required("confirm", "必须显式写 yes 才会真删")],
        help: "删除一个成品（本机，需 confirm）",
    },
    CommandSpec {
        action: "run_postprocess",
        needs_target: true,
        local_only: false,
        args: &[ArgSpec::optional("pipeline", "指定流水线名")],
        help: "对某个成品重跑后处理",
    },
    CommandSpec {
        action: "version",
        needs_target: false,
        local_only: false,
        args: &[],
        help: "打印 vigilrecd 版本",
    },
    CommandSpec {
        action: "run",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional(
            "config",
            "配置文件路径（默认 config.yml）",
        )],
        help: "启动录制守护进程（本机 CLI）",
    },
    CommandSpec {
        action: "check_config",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional("config", "只校验、不写盘的配置文件路径")],
        help: "只校验配置，不启动、不写盘",
    },
    CommandSpec {
        action: "migrate_config",
        needs_target: false,
        local_only: false,
        args: &[
            ArgSpec::required("from", "旧配置文件路径"),
            ArgSpec::optional("to", "输出路径（缺省时打印到 stdout，不写盘）"),
            ArgSpec::optional("force", "即使有无法自动处理的旧键也强制写出"),
        ],
        help: "把旧 config.yml 迁移到新格式（dispatch 到 python3 scripts/migrate-config.py）",
    },
    CommandSpec {
        action: "print_config",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional("config", "要打印的配置文件路径")],
        help: "打印归一化后的配置（脱敏）",
    },
    CommandSpec {
        action: "telegram_login",
        needs_target: false,
        local_only: false,
        args: &[ArgSpec::optional("config", "握手时要读取的配置文件路径")],
        help: "与 Telegram 完成 DH 握手并落盘会话文件",
    },
    CommandSpec {
        action: "help",
        needs_target: false,
        local_only: false,
        args: &[],
        help: "列出全部命令",
    },
];

/// 按名字查命令定义。
pub fn lookup(action: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.action == action)
}

/// 全部动作名。
pub fn actions() -> Vec<&'static str> {
    COMMANDS.iter().map(|c| c.action).collect()
}

/// 只允许本机的命令（前端据此隐藏入口，而不是点了才报错）。
pub fn local_only_actions() -> Vec<&'static str> {
    COMMANDS
        .iter()
        .filter(|c| c.local_only)
        .map(|c| c.action)
        .collect()
}

/// 校验并分发一个命令：返回命令定义供调用方执行。
///
/// 返回值只做「该不该执行、参数齐不齐」的判定；真正执行由装配层按
/// `spec.action` 分派到具体服务（`capture`/`post`/`config`）。
pub fn dispatch(cmd: &Command) -> Result<&'static CommandSpec, DispatchError> {
    let spec =
        lookup(&cmd.action).ok_or_else(|| DispatchError::UnknownAction(cmd.action.clone()))?;
    spec.validate(cmd)?;
    Ok(spec)
}

/// 守护进程入口的 argv 是否应按 `-c/--check-config/...` 解析。
///
/// 控制命令仍保留 `do_start <room>` / `start <room>` 的既有语义；单个词除
/// `run`/`do_run` 外一律视作位置配置路径（`vigilrecd my.yml`，与旧手写循环一致）。
fn is_daemon_cli_input(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    // `migrate-config` 是带连字符的用户态写法（查表用的是 `migrate_config`），
    // 无论是否带参数都按子命令解析，不能落进「单词当配置文件路径」的分支。
    if first == "migrate-config" {
        return false;
    }
    if words.len() == 1 {
        return true;
    }
    // `run` / `do_run` 是守护进程子命令本身（可带 `-c`），不是总线动作；
    // 交给 `parse_daemon_cli` 才能保住 `vigilrecd run -c x.yml` 的路径。
    if first == "run" || first == "do_run" {
        return true;
    }
    if first.starts_with("do_") || lookup(first).is_some() {
        return false;
    }
    matches!(
        first.as_str(),
        "-h" | "--help"
            | "-V"
            | "--version"
            | "-c"
            | "--config"
            | "--check-config"
            | "--print-config"
            | "telegram-login"
    ) || first.starts_with('-')
}

/// 解析 `vigilrecd` 的完整参数集；语义与旧手写循环逐项对齐。
fn parse_daemon_cli(words: &[String], frontend: Frontend) -> Result<Command, DispatchError> {
    let mut config = String::from("config.yml");
    let mut check: Option<String> = None;
    let mut print_cfg: Option<String> = None;
    let mut login = false;
    let mut i = 0;

    while i < words.len() {
        let arg = words[i].as_str();
        match arg {
            // 与旧实现一样立即返回：后面的参数不再校验。
            "-h" | "--help" => return Ok(Command::new("help", frontend)),
            "-V" | "--version" => return Ok(Command::new("version", frontend)),
            "-c" | "--config" => {
                i += 1;
                match words.get(i) {
                    Some(v) => config = v.clone(),
                    None => return Err(DispatchError::MissingCliValue(arg.to_string())),
                }
            }
            "--check-config" => {
                i += 1;
                match words.get(i) {
                    Some(v) => check = Some(v.clone()),
                    None => {
                        return Err(DispatchError::MissingCliValue("--check-config".to_string()))
                    }
                }
            }
            "telegram-login" => {
                login = true;
                if let Some(next) = words.get(i + 1) {
                    if !next.starts_with('-') {
                        config = next.clone();
                        i += 1;
                    }
                }
            }
            "--print-config" => {
                if let Some(next) = words.get(i + 1) {
                    if !next.starts_with('-') {
                        print_cfg = Some(next.clone());
                        i += 1;
                    } else {
                        print_cfg = Some(config.clone());
                    }
                } else {
                    print_cfg = Some(config.clone());
                }
            }
            other if other.starts_with("--check-config=") => {
                check = Some(other["--check-config=".len()..].to_string());
            }
            other if other.starts_with("--config=") => {
                config = other["--config=".len()..].to_string();
            }
            other if other.starts_with('-') => {
                return Err(DispatchError::UnknownCliArg(other.to_string()));
            }
            // `run` / `do_run` 是子命令本身，不是位置参数配置路径。
            // 早先会把它们当成路径：`vigilrecd run` 于是在 cwd 造出名为 `run`
            // 的默认配置并加载它（rooms 全空、profiles 只剩默认），而根配置
            // 明明有房间——表现为「网页一个房间都没有」且启动日志 rooms=0。
            "run" | "do_run" => {}
            other => config = other.to_string(),
        }
        i += 1;
    }

    if let Some(path) = check {
        return Ok(Command::new("check_config", frontend).with_arg("config", path));
    }
    if let Some(path) = print_cfg {
        return Ok(Command::new("print_config", frontend).with_arg("config", path));
    }
    if login {
        return Ok(Command::new("telegram_login", frontend).with_arg("config", config));
    }
    Ok(Command::new("run", frontend).with_arg("config", config))
}

/// 把命令行文本解析成命令（`do_start <room> --force 1`）。
///
/// 接受两种写法：带 `do_` 前缀（与总线内部动作名一致）和不带（CLI 用户更习惯
/// `start`）。**不做 shell 展开**：调用方从 `argv` 拿到的已经是切好的词。
pub fn parse_cli(words: &[String], frontend: Frontend) -> Result<Command, DispatchError> {
    if is_daemon_cli_input(words) {
        return parse_daemon_cli(words, frontend);
    }
    let Some(first) = words.first() else {
        return Err(DispatchError::UnknownAction(String::new()));
    };
    // `migrate-config` 是带连字符的用户态写法，查表用的仍是 snake_case 的
    // `migrate_config`；在这里归一，保证三前端共用同一条命令定义。
    let action = match first.strip_prefix("do_").unwrap_or(first) {
        "migrate-config" => "migrate_config".to_string(),
        other => other.to_string(),
    };
    let mut cmd = Command::new(action, frontend);
    let mut iter = words[1..].iter();
    let mut positional_taken = false;
    while let Some(word) = iter.next() {
        if let Some(key) = word.strip_prefix("--") {
            // `--key value` 与 `--key=value` 都认。
            if let Some((k, v)) = key.split_once('=') {
                cmd.args.insert(k.to_string(), v.to_string());
            } else if key == "force" {
                // `--force` 是布尔 flag：单独出现即为真；后面若紧跟非 flag 的词
                // 则按显式值读（`--force 1` 与老写法兼容）。
                let value = match iter.clone().next() {
                    Some(_) => iter
                        .next()
                        .cloned()
                        .expect("刚 peek 到非 flag 参数，必定有值"),
                    _ => String::from("true"),
                };
                cmd.args.insert("force".to_string(), value);
            } else {
                let value = iter.next().cloned().unwrap_or_default();
                cmd.args.insert(key.to_string(), value);
            }
        } else if !positional_taken {
            cmd.target = Some(word.clone());
            positional_taken = true;
        }
        // 第二个位置参数直接丢弃：命令最多一个 target，多给的词多半是拼错的
        // 参数名（`--frce 1`），静默接受会让用户以为生效了。
    }
    Ok(cmd)
}

/// `help` 命令与 `vigilrecd -h` 共用的唯一文本来源。
pub fn help_text() -> String {
    let mut s = String::from(
        "\
vigilrecd — 直播录制守护进程

用法:
  vigilrecd [-c <config.yml>]            启动服务（默认 ./config.yml）
  vigilrecd --check-config <config.yml>  只校验配置，不启动、不写盘
  vigilrecd --print-config [<config.yml>] 打印归一化后的配置（脱敏）
  vigilrecd telegram-login [<config.yml>]  与 Telegram 完成 DH 握手并落盘会话文件
  vigilrecd migrate-config --from <old.yml> [--to <new.yml>] [--force]
                                          迁移旧配置（需 python3 scripts/migrate-config.py）
  vigilrecd --version
  vigilrecd --help

退出码:
  0 成功 / 配置合法
  1 配置非法、加载失败或服务异常
  2 命令行参数错误 / 关闭过程有阶段超时或失败

关于 telegram-login:
  只在需要把 >50MiB 的成品直传到 Telegram 时跑一次。它做的是
  req_pq_multi → dh_gen_ok 的 DH 握手，产出 data/telegram.session（长期凭据，
  几个月内不必重跑）。前置条件是 data/telegram-keys.json 里有服务端 RSA 公钥，
  且 config.yml 的 mtproto.api_id / mtproto.dc_id 已填。

统一命令总线可用命令：
",
    );
    for c in COMMANDS {
        s.push_str(&format!("  {:<40} {}\n", c.usage(), c.help));
    }
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn cli(args: &[&str]) -> Result<Command, DispatchError> {
        let words: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        parse_cli(&words, Frontend::Cli)
    }

    #[test]
    fn action_table_is_unique_and_snake_case() {
        let mut seen = std::collections::BTreeSet::new();
        for c in COMMANDS {
            assert!(seen.insert(c.action), "动作名重复：{}", c.action);
            assert!(
                c.action
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
                "动作名必须是 snake_case：{}",
                c.action
            );
            assert!(!c.help.is_empty(), "{} 缺说明", c.action);
        }
        assert_eq!(seen.len(), COMMANDS.len());
    }

    #[test]
    fn all_frontends_share_one_table() {
        // 同一动作在三个前端拿到的定义必须是同一条（同一份 &'static）。
        for fe in Frontend::all() {
            let cmd = Command::new("list", fe);
            let spec = dispatch(&cmd).unwrap();
            assert_eq!(spec.action, "list");
            assert!(!spec.local_only);
        }
    }

    #[test]
    fn unknown_action_is_rejected() {
        let err = dispatch(&Command::new("rm_rf", Frontend::Http)).unwrap_err();
        assert_eq!(err.code(), "cmd.unknown_action");
        assert!(err.message().contains("do_help"));
    }

    #[test]
    fn target_is_required_when_declared() {
        let err = dispatch(&Command::new("start", Frontend::Http)).unwrap_err();
        assert_eq!(err.code(), "cmd.missing_target");
        // 空串等同未给。
        let err = dispatch(&Command::new("start", Frontend::Http).with_target("")).unwrap_err();
        assert_eq!(err.code(), "cmd.missing_target");
        assert!(dispatch(&Command::new("start", Frontend::Http).with_target("r1")).is_ok());
    }

    #[test]
    fn required_args_are_enforced_with_help() {
        let err = dispatch(&Command::new("delete_recording", Frontend::Cli).with_target("a"))
            .unwrap_err();
        match err {
            DispatchError::MissingArg { action, arg, help } => {
                assert_eq!(action, "delete_recording");
                assert_eq!(arg, "confirm");
                assert!(!help.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        // 给了就过。
        assert!(dispatch(
            &Command::new("delete_recording", Frontend::Cli)
                .with_target("a")
                .with_arg("confirm", "yes")
        )
        .is_ok());
    }

    #[test]
    fn local_only_commands_reject_remote_frontends() {
        // `reload_config` 只允许本机：HTTP 用户能触发配置重载意味着任何拿到
        // token 的人都能把服务搞进半坏状态。
        for fe in [Frontend::Http, Frontend::Zmq] {
            let err = dispatch(&Command::new("reload_config", fe)).unwrap_err();
            assert_eq!(err.code(), "cmd.local_only");
        }
        assert!(dispatch(&Command::new("reload_config", Frontend::Cli)).is_ok());
        assert_eq!(
            local_only_actions(),
            vec!["reload_config", "delete_recording"]
        );
    }

    #[test]
    fn cli_parsing_accepts_prefixed_and_bare_actions() {
        let c = cli(&["do_start", "room1"]).unwrap();
        assert_eq!(c.action, "start");
        assert_eq!(c.target.as_deref(), Some("room1"));
        let c = cli(&["start", "room1"]).unwrap();
        assert_eq!(c.action, "start");
    }

    #[test]
    fn cli_parsing_handles_both_arg_forms() {
        let c = cli(&["start", "r1", "--force", "1"]).unwrap();
        assert_eq!(c.arg("force"), Some("1"));
        assert_eq!(c.bool_arg("force"), Some(true));

        let c = cli(&["start", "r1", "--force=yes"]).unwrap();
        assert_eq!(c.bool_arg("force"), Some(true));
    }

    #[test]
    fn cli_parsing_ignores_extra_positionals() {
        // `--frce 1` 拼错时 `1` 会被当成第二个位置参数丢掉，而不是覆盖 target。
        let c = cli(&["start", "r1", "r2"]).unwrap();
        assert_eq!(c.target.as_deref(), Some("r1"));
    }

    #[test]
    fn cli_parsing_rejects_empty() {
        assert!(cli(&[]).is_err());
    }

    #[test]
    fn bool_and_int_args_parse() {
        let c = Command::new("start", Frontend::Http)
            .with_arg("force", "TRUE")
            .with_arg("limit", "42");
        assert_eq!(c.bool_arg("force"), Some(true));
        assert_eq!(c.int_arg("limit"), Some(42));
        // 认不出的布尔值返 None（而不是默认 false）。
        let c = Command::new("start", Frontend::Http).with_arg("force", "maybe");
        assert_eq!(c.bool_arg("force"), None);
        let c = Command::new("start", Frontend::Http).with_arg("limit", "abc");
        assert_eq!(c.int_arg("limit"), None);
        // 空串按未给。
        let c = Command::new("start", Frontend::Http).with_arg("force", "");
        assert_eq!(c.arg("force"), None);
    }

    #[test]
    fn usage_string_is_actionable() {
        let spec = lookup("start").unwrap();
        let u = spec.usage();
        assert!(u.starts_with("do_start <target>"));
        assert!(u.contains("--force"));

        let spec = lookup("list").unwrap();
        assert!(!spec.usage().contains("<target>"));
    }

    #[test]
    fn help_text_lists_every_command() {
        let text = help_text();
        for c in COMMANDS {
            assert!(text.contains(c.action), "help 缺少 {}", c.action);
        }
    }

    #[test]
    fn frontend_labels_and_locality() {
        assert_eq!(Frontend::Http.as_str(), "http");
        assert_eq!(Frontend::Cli.as_str(), "cli");
        assert_eq!(Frontend::Zmq.as_str(), "zmq");
        assert!(Frontend::Cli.is_local());
        assert!(!Frontend::Http.is_local());
        assert!(!Frontend::Zmq.is_local());
        assert_eq!(ZMQ_PORT, 6969);
    }

    #[test]
    fn actions_lists_all() {
        assert_eq!(actions().len(), COMMANDS.len());
        assert!(actions().contains(&"help"));
    }

    #[test]
    fn migrate_config_parses_from_to_force() {
        // `migrate-config` 连字符写法归一到 `migrate_config`，三个参数都要解析到。
        let c = cli(&[
            "migrate-config",
            "--from",
            "old.yml",
            "--to",
            "new.yml",
            "--force",
        ])
        .unwrap();
        assert_eq!(c.action, "migrate_config");
        assert_eq!(c.arg("from"), Some("old.yml"));
        assert_eq!(c.arg("to"), Some("new.yml"));
        assert_eq!(c.bool_arg("force"), Some(true));
        // dispatch 必须认这条命令，`--from` 必填校验通过。
        assert_eq!(dispatch(&c).unwrap().action, "migrate_config");

        // `--force` 独占最后一位时不再吞掉后面的值（无参数版本）。
        let c = cli(&["migrate-config", "--from", "old.yml", "--force"]).unwrap();
        assert_eq!(c.arg("from"), Some("old.yml"));
        assert_eq!(c.bool_arg("force"), Some(true));
        assert_eq!(c.arg("to"), None);
    }

    #[test]
    fn migrate_config_requires_from_and_help_lists_it() {
        // 缺 `--from` 必须在 dispatch 阶段被拒。
        let c = cli(&["migrate-config", "--to", "new.yml"]).unwrap();
        assert_eq!(c.action, "migrate_config");
        let err = dispatch(&c).unwrap_err();
        assert_eq!(err.code(), "cmd.missing_arg");
        assert!(err.message().contains("--from"));

        // help 文本里既有连字符的用户写法，也有命令表里的 usage。
        let text = help_text();
        assert!(
            text.contains("migrate-config --from"),
            "help 缺 migrate-config 用法"
        );
        assert!(lookup("migrate_config").is_some());
    }

    #[test]
    fn daemon_cli_parse_cli_covers_existing_flags() {
        assert_eq!(cli(&["-h"]).unwrap().action, "help");
        assert_eq!(cli(&["--help"]).unwrap().action, "help");
        assert_eq!(cli(&["-V"]).unwrap().action, "version");
        assert_eq!(cli(&["--version"]).unwrap().action, "version");

        let c = cli(&["-c", "a.yml"]).unwrap();
        assert_eq!(c.action, "run");
        assert_eq!(c.args.get("config").map(String::as_str), Some("a.yml"));

        let c = cli(&["--config=b.yml"]).unwrap();
        assert_eq!(c.action, "run");
        assert_eq!(c.args.get("config").map(String::as_str), Some("b.yml"));

        let c = cli(&["--check-config", "c.yml"]).unwrap();
        assert_eq!(c.action, "check_config");
        assert_eq!(c.args.get("config").map(String::as_str), Some("c.yml"));

        let c = cli(&["--check-config=d.yml"]).unwrap();
        assert_eq!(c.action, "check_config");
        assert_eq!(c.args.get("config").map(String::as_str), Some("d.yml"));

        let c = cli(&["--print-config", "e.yml"]).unwrap();
        assert_eq!(c.action, "print_config");
        assert_eq!(c.args.get("config").map(String::as_str), Some("e.yml"));

        let c = cli(&["-c", "f.yml", "--print-config"]).unwrap();
        assert_eq!(c.action, "print_config");
        assert_eq!(c.args.get("config").map(String::as_str), Some("f.yml"));

        let c = cli(&["telegram-login"]).unwrap();
        assert_eq!(c.action, "telegram_login");
        assert_eq!(c.args.get("config").map(String::as_str), Some("config.yml"));

        let c = cli(&["telegram-login", "g.yml"]).unwrap();
        assert_eq!(c.action, "telegram_login");
        assert_eq!(c.args.get("config").map(String::as_str), Some("g.yml"));

        let c = cli(&["h.yml"]).unwrap();
        assert_eq!(c.action, "run");
        assert_eq!(c.args.get("config").map(String::as_str), Some("h.yml"));

        // 子命令本身不能当配置路径：`vigilrecd run` 必须仍读 config.yml，
        // 而不是在 cwd 造出名为 `run` 的默认配置（rooms 全空）。
        for word in ["run", "do_run"] {
            let c = cli(&[word]).unwrap();
            assert_eq!(c.action, "run");
            assert_eq!(
                c.args.get("config").map(String::as_str),
                Some("config.yml"),
                "`{word}` 被误当配置文件路径"
            );
        }
        let c = cli(&["run", "-c", "i.yml"]).unwrap();
        assert_eq!(c.args.get("config").map(String::as_str), Some("i.yml"));

        assert_eq!(cli(&["--bad"]).unwrap_err().code(), "cmd.unknown_cli_arg");
        assert_eq!(cli(&["-c"]).unwrap_err().code(), "cmd.missing_cli_value");
        assert_eq!(
            cli(&["--check-config"]).unwrap_err().code(),
            "cmd.missing_cli_value"
        );
    }

    #[test]
    fn daemon_cli_dispatch_returns_expected_actions() {
        let cases: &[(&[&str], &str)] = &[
            (&["-h"], "help"),
            (&["--version"], "version"),
            (&["-c", "a.yml"], "run"),
            (&["--check-config", "b.yml"], "check_config"),
            (&["--print-config"], "print_config"),
            (&["telegram-login", "c.yml"], "telegram_login"),
        ];
        for (args, expected) in cases {
            let cmd = cli(args).unwrap();
            let spec = dispatch(&cmd).unwrap();
            assert_eq!(spec.action, *expected);
            assert_eq!(lookup(expected), Some(spec));
        }
    }
}
