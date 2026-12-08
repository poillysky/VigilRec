//! vigilrecd — 单二进制入口。main 极薄：解析命令行 → 加载 config → app::run()。
//!
//! 命令行参数统一走 `vigilrec_config` 命令总线：`parse_cli` 把 argv 归一成
//! `Command`，`dispatch` 做白名单校验，`help_text` 是 `-h` 的唯一文本来源。
//! 这样 CLI 与 HTTP/ZMQ 共用同一张命令表，不会各写一套参数语义。
//!
//! `--check-config` 必须零副作用：脚本（`release.sh`、`migrate-config.py`）
//! 会拿它验证配置，而 `load()` 在文件不存在时会写一份默认配置回去。因此
//! check 分支仍走 `read_to_string → from_str → validate`，不经过 `load()`。

use std::process::ExitCode;

use vigilrec_config::{dispatch, help_text, lookup, parse_cli, Frontend, COMMANDS, ZMQ_PORT};

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_cli(&words, Frontend::Cli) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let spec = match dispatch(&cmd) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    // 表、lookup 与 dispatch 必须指向同一条定义，避免命令表漂移后仍执行旧动作。
    if !COMMANDS.iter().any(|c| c.action == spec.action) || lookup(&cmd.action) != Some(spec) {
        eprintln!("命令总线不一致：{}", cmd.action);
        return ExitCode::from(2);
    }

    let config_path = cmd
        .args
        .get("config")
        .cloned()
        .unwrap_or_else(|| String::from("config.yml"));

    match spec.action {
        "help" => {
            print!("{}\nZMQ 控制端口（默认）: {}\n", help_text(), ZMQ_PORT);
            return ExitCode::SUCCESS;
        }
        "version" => {
            println!("vigilrecd {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        "check_config" => return check_config(&config_path),
        "print_config" => return print_config(&config_path),
        "migrate_config" => return migrate_config(&cmd),
        "telegram_login" => return telegram_login(&config_path),
        "run" => {}
        other => {
            eprintln!("未知参数：{other}\n\n{}", help_text());
            return ExitCode::from(2);
        }
    }

    let cfg = vigilrec_config::load(&config_path).unwrap_or_else(|e| {
        eprintln!("配置加载失败（{config_path}）: {e}");
        std::process::exit(1);
    });
    // `app::run` 需要知道配置文件的**路径**（`PUT /api/config` 要写回同一个文件），
    // 但内容已经读好了。用一个环境变量传路径，避免为这一个字符串再改签名——
    // `main` 是唯一调用方。
    std::env::set_var("VIGILREC_CONFIG", &config_path);
    ExitCode::from(vigilrec_app::run(cfg))
}

/// 把旧配置迁移到新格式。映射表只有 `scripts/migrate-config.py` 一份，这里只做
/// 进程调度：CLI 参数归一成脚本参数，脚本自身的 stdout/stderr 直接继承给终端。
///
/// Python 不可用时给明确错误码与提示，而不是让 `spawn` 的裸 io 错误冒出去。
fn migrate_config(cmd: &vigilrec_config::Command) -> ExitCode {
    let from = match cmd.arg("from") {
        Some(v) => v,
        None => {
            eprintln!("migrate-config 缺少 --from（dispatch 校验应已拦截）");
            return ExitCode::FAILURE;
        }
    };
    let to = cmd.arg("to");
    let force = cmd.bool_arg("force").unwrap_or(false);

    // 脚本相对仓库根；运行时 cwd 可能是任意目录，按几种常见布局找。
    let script = locate_migrate_script().unwrap_or_else(|| {
        eprintln!("找不到 scripts/migrate-config.py；请在仓库根运行，或用 VIGILREC_MIGRATE_SCRIPT 指定脚本路径");
        std::process::exit(2);
    });

    spawn_migrate(&script, from, to, force)
}

/// 统一构造并等待 `python3 scripts/migrate-config.py <from> [-o <to>] [--force]`。
fn spawn_migrate(script: &std::path::Path, from: &str, to: Option<&str>, force: bool) -> ExitCode {
    let mut c = std::process::Command::new("python3");
    c.arg(script).arg(from);
    if let Some(to) = to {
        c.arg("-o").arg(to);
    }
    if force {
        c.arg("--force");
    }
    match c.status() {
        Ok(st) => ExitCode::from(st.code().unwrap_or(1) as u8),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("python3 不可用：未找到 python3（需要 Python 3 + PyYAML 才能迁移配置）");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("迁移脚本执行失败：{e}");
            ExitCode::FAILURE
        }
    }
}

/// 从 cwd 或可执行文件相邻目录定位 `scripts/migrate-config.py`。
fn locate_migrate_script() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("VIGILREC_MIGRATE_SCRIPT") {
        let pb = std::path::PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let rel = std::path::Path::new("scripts").join("migrate-config.py");
    if rel.is_file() {
        return Some(rel);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for base in [
                dir,
                dir.parent().unwrap_or(dir),
                dir.parent().and_then(|p| p.parent()).unwrap_or(dir),
            ] {
                let cand = base.join(&rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// 与 Telegram 完成一次 DH 握手并把会话落盘。
///
/// ## 为什么要显式跑，而不是守护进程启动时自动握手
///
/// 握手会写 `data/telegram.session`，那是**长期凭据**（几个月内不必重跑）。
/// 自动握手意味着每次启动都重写一次：一来多一次无谓的网络往返，二来一旦
/// 某次握手拿到坏 key，会把上一次好的覆盖掉——而坏 key 的表现是「连上了但
/// 所有查询都超时」，从日志上看不出根因。
///
/// ## 为什么只做 DH，不做用户登录
///
/// `upload.saveBigFilePart` + `messages.sendMedia` 只需要 `auth_key`，不需要
/// 用户身份（见 `docs/2-分层设计/18-通知与告警分发.md` §6.3.2）。真正的用户
/// 登录要手机号 + 验证码 + 可能的二级密码，无人值守场景下没法自动完成。
fn telegram_login(config_path: &str) -> ExitCode {
    let cfg = match vigilrec_config::load(config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置加载失败（{config_path}）: {e}");
            return ExitCode::FAILURE;
        }
    };
    if cfg.mtproto.api_id <= 0 {
        eprintln!(
            "mtproto.api_id 未填（当前 {}）。到 my.telegram.org 申请后写进 {config_path}。",
            cfg.mtproto.api_id
        );
        return ExitCode::FAILURE;
    }
    // 公钥表与 MTProto 会话都是凭据，统一落 `data/secrets/`。
    let secrets_dir = std::path::PathBuf::from(vigilrec_state::DEFAULT_DATA_DIR).join("secrets");
    let keys_path = cfg.mtproto.keys_path(&secrets_dir);
    let session_path = cfg.mtproto.session_path(&secrets_dir);
    let keys = match vigilrec_mtproto::PublicKeyTable::load(&keys_path) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("公钥表不可用（{}）: {e}", keys_path.display());
            return ExitCode::FAILURE;
        }
    };
    if let Some(parent) = session_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("会话目录创建失败（{}）: {e}", parent.display());
            return ExitCode::FAILURE;
        }
    }
    let dc_id = cfg.mtproto.dc_id();
    let now_ms = vigilrec_state::disk::now_ms() as i64;
    // 单线程 runtime 就够：握手是串行的六个报文。
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tokio 运行时创建失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(vigilrec_mtproto::login(dc_id, &keys, &session_path, now_ms)) {
        Ok(out) => {
            let id: String = out.auth_key_id.iter().map(|b| format!("{b:02x}")).collect();
            println!(
                "登录成功：DC{} auth_key_id={id} 会话已写入 {}",
                out.dc_id,
                out.path.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("握手失败（{}）: {e}", e.code());
            ExitCode::FAILURE
        }
    }
}

/// 只校验、不写盘。
///
/// **不能用 `load()`**：`load()` 在文件不存在时会落一份默认配置，而
/// `--check-config` 的语义是「只读」。这里手写「读 → 解析 → normalize →
/// validate」三步，缺一步都会漏掉某类错误（normalize 补默认值后 validate
/// 才看得到真实取值）。
fn check_config(path: &str) -> ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("读取失败（{path}）: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = match vigilrec_config::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("解析失败（{path}）: {e}");
            return ExitCode::FAILURE;
        }
    };
    match cfg.validate() {
        Ok(()) => {
            println!("配置合法：{path}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("校验失败（{path}）: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 打印归一化后的配置（**脱敏**）。
fn print_config(path: &str) -> ExitCode {
    let cfg = match vigilrec_config::load(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置加载失败（{path}）: {e}");
            return ExitCode::FAILURE;
        }
    };
    match serde_yaml::to_string(&cfg.masked()) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("序列化失败: {e}");
            ExitCode::FAILURE
        }
    }
}
