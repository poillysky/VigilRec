//! vigilrec-config — 配置模型、默认值、归一化、加载/保存。
//!
//! 结构拆分（对齐 docs 04§12.2 / 03）：
//! - `model`   ：数据模型（与 config.yml 一字段一键）
//! - `normalize`：补默认值 / 兜底非法值
//! - `validate`：范围/类型校验（拒绝非法配置）
//! - `store`   ：ArcSwap 快照 + diff + 热重载（后续小任务）
//! - `mask`    ：敏感字段脱敏（后续小任务）
//!
//! 本文件先提供地基：`Config` 的重新导出、`load()`/`save()`。
//! `load()` 行为对齐旧 Go：文件不存在 → 落默认并写回；存在 → Default 打底 + 反序列化 + normalize。

pub mod clock;
pub mod command;
pub mod errcode;
pub mod layering;
pub mod mask;
pub mod media_ext;
pub mod metrics;
pub mod model;
pub mod normalize;
pub mod obs;
pub mod paths;
pub mod process;
pub mod profile;
pub mod security;
pub mod status;
pub mod store;
pub mod units;
pub mod validate;
pub mod watch;

pub use command::{
    actions, dispatch, help_text, local_only_actions, lookup, parse_cli, ArgSpec, Command,
    CommandSpec, DispatchError, Frontend, COMMANDS, ZMQ_PORT,
};
pub use errcode::{alert_key, ErrCode, ErrorClass};
pub use metrics::{
    ActorMetrics, Histogram, MetricsLevel, PipelineMetrics, ALERT_DISK_ERROR, ALERT_DISK_LOW,
    ALERT_DISK_OK, SEGMENT_BUCKETS,
};
pub use model::*;
pub use process::{
    summarize, ProcessRole, ProcessSampler, ProcessSnapshot, ProcessUsageEntry, SAMPLE_WINDOW_MS,
};
pub use profile::{
    DiskWatermarkConfig, DomainKind, NsfwGuardConfig, ProbeBudgetConfig, ProfileConfig, ProfileLeg,
    ProfileProxyGroup, ResolvedProfile, RetentionPolicy, DEFAULT_BLUR_RADIUS, DEFAULT_MAX_INFLIGHT,
    DEFAULT_MIN_INTERVAL_MS, DEFAULT_PROFILE_ID,
};
pub use security::{
    compact_log_value, is_allowed_scheme, is_safe_file_name, is_sensitive_key, looks_like_secret,
    redact_json_line, redact_line, redact_text, resolve_within, restrict_permissions,
    safe_url_for_log, sanitize_file_name, scheme_of, sensitive_keys, strip_userinfo,
    userinfo_password, validate_concurrency, validate_outbound_url, SecurityError, ALLOWED_SCHEMES,
    DIR_MODE_PRIVATE, FILE_MODE_SECRET, MAX_LOG_FIELD_CHARS, REDACTED, SENSITIVE_KEY_HINTS,
    SENSITIVE_VALUE_PREFIXES,
};
pub use status::{
    HealthReport, Liveness, ProbeOutcome, Reachability, Readiness, DB_PROBE_TIMEOUT,
    DEFAULT_MAX_IDLE_SECS, PROBE_TIMEOUT, REACHABLE_MS,
};

use std::path::Path;

/// 配置加载/保存错误。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("读取配置文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("解析配置失败: {0}")]
    Parse(#[from] serde_yaml::Error),
    #[error("配置校验失败: {0}")]
    Validate(#[from] validate::ValidateError),
}

/// 从路径加载配置。
///
/// - 文件不存在 → 用默认配置并写回该路径，返回默认配置。
/// - 文件存在   → `Default` 打底 + yaml 覆盖 + `normalize()`。
pub fn load(path: impl AsRef<Path>) -> Result<Config, ConfigError> {
    let path = path.as_ref();
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mut cfg: Config = serde_yaml::from_str(&text)?;
            cfg.normalize();
            // 入口即校验（对齐 girlscam load）：凡是直接 load() 的调用点也拿不到
            // 非法配置，而不是把校验责任下推给散落的调用方。
            cfg.validate()?;
            Ok(cfg)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.validate()?;
            save(&cfg, path)?;
            Ok(cfg)
        }
        Err(e) => Err(ConfigError::Io(e)),
    }
}

/// 从字符串解析配置（测试 / 内存场景）。
pub fn from_str(text: &str) -> Result<Config, ConfigError> {
    let mut cfg: Config = serde_yaml::from_str(text)?;
    cfg.normalize();
    Ok(cfg)
}

/// 保存配置到路径（自动建父目录，**原子写**）。
///
/// 流程（对齐 girlscam `config/lib.rs` save）：写同目录临时文件 `.name.tmp`
/// （Unix 下 0600，config.yml 里含 Cookie/Token，不能让同机其他用户读到）→
/// `sync_all` 落盘 → `rename` 原子替换 → 对父目录再 `sync_all`（确保 rename
/// 本身持久化）→ rename 失败（如跨文件系统/bind-mount）时退化为就地 truncate
/// 写兜底。这样掉电/崩溃不会留下半截或损坏的 config.yml。
pub fn save(cfg: &Config, path: impl AsRef<Path>) -> Result<(), ConfigError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        if parent != Path::new("") {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = serde_yaml::to_string(cfg)?;
    atomic_write(path, text.as_bytes())
}

/// 目标文件是否是挂载点（如 Docker 单文件 bind-mount：`/app/config.yml`）。
///
/// 单文件 bind-mount 的 `rename(tmp → config.yml)` 在 Linux 上必然 `EBUSY`；
/// 提前识别后直接就地写，避免每次保存都留下失败告警与 tmp 文件。绝大多数
/// 普通文件与父目录同设备，不会命中。
#[cfg(unix)]
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(file) = std::fs::metadata(path) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(dir) = std::fs::metadata(parent) else {
        return false;
    };
    file.dev() != dir.dev()
}

/// 就地写配置（truncate + 0600 + fsync）：仅用于无法原子替换的挂载点或 rename 失败兜底。
fn write_in_place(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// 原子写文件：tmp(0600)+fsync+rename+目录 fsync；挂载点 / rename 失败退化就地写。
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    #[cfg(unix)]
    if is_mount_point(path) {
        tracing::debug!(path = %path.display(), "配置文件为挂载点，就地写入（无法 rename 原子替换）");
        return write_in_place(path, bytes);
    }
    use std::io::Write;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.yml".to_string());
    // tmp 放在同目录，保证 rename 是同文件系统的原子操作。
    let tmp = path.with_file_name(format!(".{file_name}.tmp"));

    let write_tmp = || -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        // 收紧权限：即便文件已存在（旧 umask 造出的 0644）也强制 0600。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    };

    write_tmp()?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => {
            // 对父目录 fsync，确保 rename 目录项持久化（掉电后仍指向新文件）。
            if let Some(parent) = path.parent() {
                if parent != Path::new("") {
                    if let Ok(dir) = std::fs::File::open(parent) {
                        let _ = dir.sync_all();
                    }
                }
            }
            Ok(())
        }
        Err(e) => {
            // 跨文件系统 / bind-mount 等 rename 不可用：清理 tmp，就地兜底写。
            let _ = std::fs::remove_file(&tmp);
            // Linux 单文件 bind-mount 是正常部署形态，不必每次保存都告警；
            // 其它原因的 rename 失败仍保留 WARN 便于排查。
            if e.raw_os_error() == Some(16) {
                tracing::debug!(%e, "配置文件为挂载点，退化为就地写入");
            } else {
                tracing::warn!(%e, "rename 临时文件失败，退化为就地写配置");
            }
            write_in_place(path, bytes)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // 守护：docs/2-分层设计/04-L0基础层.md §12.1 完整配置样例必须 1:1 可解析，
    // 文档样例一旦与 model 漂移此测试即失败（含新增 net/record 段）。
    #[test]
    fn doc_sample_12_1_parses() {
        // 文档会随版本归档到 `docs/归档/<日期>/`。按「现行目录优先，其次各归档
        // 日期倒序」逐个候选查找，避免新增一个不含该文档的归档日期就把测试打挂。
        let md_path = {
            let mut candidates = vec![std::path::PathBuf::from(
                "../../docs/2-分层设计/04-L0基础层.md",
            )];
            if let Ok(rd) = std::fs::read_dir("../../docs/归档") {
                let mut dates: Vec<_> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                dates.sort();
                for d in dates.iter().rev() {
                    candidates.push(d.join("2-分层设计/04-L0基础层.md"));
                }
            }
            candidates
                .into_iter()
                .find(|p| p.exists())
                .expect("找不到 04-L0基础层.md（现行目录与所有归档目录都没有）")
        };
        let md = std::fs::read_to_string(md_path).unwrap();
        let start = md.find("### 12.1").expect("缺 §12.1 标题");
        let fence = md[start..].find("```yaml").expect("缺 yaml 代码块") + start;
        let body_start = fence + "```yaml".len();
        let end = md[body_start..].find("```").expect("代码块未闭合") + body_start;
        let yaml = md[body_start..end].trim_start_matches('\n');
        let c = from_str(yaml).expect("§12.1 样例应可解析");
        assert_eq!(c.net.browser_profile, "chrome");
        assert_eq!(c.record.poll_interval_ms, 1200);
        // 域 Profile：样例必须带上 default + nsfw-adult，且能解析成 effective profile
        assert!(c.profiles.contains_key("default"));
        assert!(c.profiles.contains_key("nsfw-adult"));
        let nsfw = c.resolve_profile(Some("nsfw-adult"));
        assert_eq!(nsfw.kind, crate::profile::DomainKind::Nsfw);
        assert_eq!(nsfw.staging_root, "/data/nsfw/staging");
        assert!(nsfw.nsfw_blur_thumbnails);
        // observe 段：默认关（内建 HTTP/SSE 永远可用，/metrics 是可选 B 面）。
        assert!(!c.observe.prometheus);
        assert_eq!(c.observe.metrics_path, "/metrics");
        assert_eq!(c.observe.room_label_len, 8);
    }

    #[test]
    fn observe_metrics_path_must_be_absolute() {
        let mut c = Config::default();
        // default profile 由 normalize 补出，校验前必须先跑一遍。
        c.normalize();
        c.observe.metrics_path = "metrics".into();
        assert!(c.validate().is_err(), "相对路径应被拒");
        c.observe.metrics_path = "/metrics".into();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn observe_room_label_len_must_be_positive() {
        let mut c = Config::default();
        c.normalize();
        c.observe.room_label_len = 0;
        assert!(c.validate().is_err());
        c.observe.room_label_len = 8;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn log_section_defaults_are_conservative() {
        let c = Config::default();
        assert_eq!(c.log.dir, "./logs");
        assert_eq!(c.log.keep_files, 10);
        assert_eq!(c.log.to_obs().keep_files, 10);
    }

    #[test]
    fn log_keep_files_zero_is_rejected() {
        let mut c = Config::default();
        c.normalize();
        assert!(c.validate().is_ok());
        // normalize 会把它抬回 10；校验层再兜一次直接构造的非法值。
        c.log.keep_files = 0;
        let err = c.validate().expect_err("0 必须被拒");
        assert!(
            err.to_string().contains("log.keep_files"),
            "错误必须指明字段：{err}"
        );
    }

    #[test]
    fn log_dir_cannot_be_filesystem_root() {
        let mut c = Config::default();
        c.normalize();
        c.log.dir = "/".into();
        let err = c.validate().expect_err("根目录必须被拒");
        assert!(
            err.to_string().contains("log.dir"),
            "错误必须指明字段：{err}"
        );
        // 空串是合法值：只输出控制台。
        c.log.dir.clear();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn update_section_defaults_are_conservative() {
        let mut c = Config::default();
        c.normalize();
        // 默认不检查更新、不允许替换自身：离线部署是常态，且单机通常没开鉴权。
        assert_eq!(c.update.tools_dir, "tools");
        assert!(c.update.ffmpeg_mirror.is_empty());
        assert!(c.update.manifest_url.is_empty());
        assert!(!c.update.allow_self_replace);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn update_urls_are_validated_as_outbound() {
        let mut c = Config::default();
        c.normalize();
        c.update.manifest_url = "file:///etc/passwd".into();
        assert!(c.validate().is_err(), "非 http(s) 清单地址应被拒");
        c.update.manifest_url = "https://example.com/manifest.json".into();
        assert!(c.validate().is_ok());
        c.update.ffmpeg_mirror = "ftp://mirror.example.com".into();
        assert!(c.validate().is_err(), "非 http(s) 镜像前缀应被拒");
        c.update.ffmpeg_mirror = "https://ghproxy.example.com/".into();
        c.normalize();
        // 尾随斜杠必须去掉，否则拼出 `https://m//BtbN/...` 被网关判穿越。
        assert_eq!(c.update.ffmpeg_mirror, "https://ghproxy.example.com");
        assert!(c.validate().is_ok());
    }

    #[test]
    fn update_tools_dir_rejects_escape() {
        let mut c = Config::default();
        c.normalize();
        c.update.tools_dir = "../outside".into();
        assert!(c.validate().is_err(), "含 .. 的工具目录应被拒");
        c.update.tools_dir = "  ".into();
        assert!(c.validate().is_err(), "空工具目录应被拒");
        c.update.tools_dir = "/opt/vigilrec/tools".into();
        assert!(c.validate().is_ok(), "绝对路径应被接受");
    }

    #[test]
    fn from_str_fills_defaults() {
        // 只给一个字段，其余靠 Default + normalize 补齐。
        let c = from_str("rpc:\n  bind: 127.0.0.1:9000\n").unwrap();
        assert_eq!(c.rpc.bind, "127.0.0.1:9000");
        assert_eq!(c.recorder.interval, 20);
        assert_eq!(c.output.staging, "./media/staging");
        assert_eq!(c.agora.uid, "0");
    }

    #[test]
    fn load_missing_writes_default() {
        let dir = std::env::temp_dir().join("vigilrec_cfg_test");
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("config.yml");
        let c = load(&p).unwrap();
        assert!(p.exists(), "文件不存在时应落默认并写回");
        assert_eq!(c.recorder.interval, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_room_enabled_semantics() {
        let c = from_str(
            "rooms:\n  - platform: baoyu\n    url: baoyu://1/2\n    name: x\n  - platform: douyin\n    url: y\n    enabled: false\n",
        )
        .unwrap();
        assert!(c.rooms[0].is_enabled(), "未写 enabled 默认启用");
        assert!(!c.rooms[1].is_enabled(), "写了 false 应禁用");
    }

    #[test]
    fn save_is_atomic_current_when_rewritten() {
        // 原子写覆盖：先写一份、再写另一份，最终内容必须是后写的那份，
        // 且不留 `.config.yml.tmp` 残留。
        let dir = std::env::temp_dir().join(format!("vigilrec_cfg_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yml");

        let mut a = Config::default();
        a.normalize();
        a.recorder.interval = 20;
        save(&a, &p).unwrap();

        let mut b = Config::default();
        b.normalize();
        b.recorder.interval = 37;
        save(&b, &p).unwrap();

        let back = load(&p).unwrap();
        assert_eq!(back.recorder.interval, 37, "覆盖后应是后写的内容");
        let tmp = dir.join(".config.yml.tmp");
        assert!(!tmp.exists(), "原子写后不应残留 tmp 文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_truncates_and_enforces_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("vigilrec_cfg_inplace_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yml");
        std::fs::write(&p, b"old-long-content").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_in_place(&p, b"new").unwrap();

        assert_eq!(std::fs::read(&p).unwrap(), b"new");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_invalid_config() {
        // load 入口即校验：非法配置（container 非 mp4）应被 load() 直接拒绝，
        // 而不是等调用方自己去 validate。
        let dir = std::env::temp_dir().join(format!("vigilrec_cfg_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yml");
        std::fs::write(&p, "output:\n  container: mkv\n").unwrap();
        assert!(
            matches!(load(&p), Err(ConfigError::Validate(_))),
            "非法配置应被 load 以 Validate 错误拒绝"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod old_compat {
    /// 旧配置**直接**喂给新模型必须被拒——旧键不是「静默忽略」而是显式报错。
    ///
    /// 这条守住 `04§12.6` 的硬约束：主配置不含兼容字段。允许旧键被静默吞掉，
    /// 用户会以为「配置生效了」，实际录制用的是默认值（比如旧 `max_reconnects`
    /// 改成 `record.pending_limit`，吞掉就等于重连阈值悄悄从 5 变成 20）。
    /// 迁移走 `scripts/migrate-config.py`，那里做改名映射并逐个报告。
    #[test]
    fn rejects_legacy_config_without_migration() {
        let text = std::fs::read_to_string("../../refs/girlcams/app/config.yml").unwrap();
        let err = super::from_str(&text).expect_err("旧配置应被拒");
        let msg = err.to_string();
        assert!(
            msg.contains("unknown field"),
            "错误应点名未知字段，实际：{msg}"
        );
    }

    /// 迁移脚本跑完之后，产物必须能被新模型解析且关键字段对得上。
    ///
    /// 这条是 `scripts/migrate-config.py` 的回归网：映射表改错（把值写成字符串、
    /// 漏改某个键）在 YAML 层面看不出来，只有反序列化才暴露。
    #[test]
    fn migrated_legacy_config_parses() {
        let raw = std::fs::read_to_string("../../refs/girlcams/app/config.yml").unwrap();
        let migrated = run_migrate(&raw);
        let c = super::from_str(&migrated).expect("迁移产物应可解析");
        // 抽查关键字段 1:1
        assert_eq!(c.rpc.bind, "127.0.0.1:18080");
        assert_eq!(c.proxy.url, "http://192.168.2.88:7893");
        assert_eq!(c.proxy.platforms, vec!["stripchat"]);
        assert_eq!(c.recorder.interval, 20);
        assert_eq!(c.recorder.max_concurrent, 20);
        assert_eq!(c.recorder.start_gate_seconds, 3);
        assert_eq!(c.recorder.flv.rw_timeout_sec, 0);
        assert_eq!(c.output.archive_merge_max_duration_sec, 7200);
        assert_eq!(c.agora.uid, "0");
        assert_eq!(c.mouflon.sync_interval, 3600);
        assert_eq!(c.monitor.event_history, 500);
        assert_eq!(c.alert.min_interval, 300);
        // 旧字段的改名落点必须真的接上（不是被丢成默认值）
        assert_eq!(c.record.empty_round_limit, 3, "max_empty_segments → 3");
        assert_eq!(c.record.pending_limit, 5, "max_reconnects → 5");
        // 平台
        assert!(c.platforms_cfg.contains_key("baoyu"));
        assert!(c.platforms_cfg.contains_key("douyin"));
        assert!(c.platforms_cfg.contains_key("stripchat"));
        // 房间
        assert_eq!(c.rooms.len(), 1);
        assert_eq!(c.rooms[0].platform, "baoyu");
        assert!(c.rooms[0].is_enabled());
        // pipeline stages
        assert_eq!(c.pipeline.stages.len(), 5);
    }

    /// 跑 `scripts/migrate-config.py`，返回迁移后的 YAML 文本。
    ///
    /// 用子进程而不是在 Rust 里重写一遍映射表：映射表只有一份（脚本里），
    /// 重写一遍就等于有两个真相，改了一边另一边不会跟着变。
    fn run_migrate(raw: &str) -> String {
        let dir = std::env::temp_dir().join(format!("vigilrec-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("old.yml");
        std::fs::write(&src, raw).unwrap();
        let out = std::process::Command::new("python3")
            .arg("../../scripts/migrate-config.py")
            .arg(&src)
            .arg("-o")
            .arg(dir.join("new.yml"))
            // `--force`：旧配置里有几个「已移除」的键（`recorder.flv.analyze_sec`
            // 等），脚本默认中止让人确认；这里要的是「产物能否被新模型解析」，
            // 所以强制写出。中止行为本身由脚本的 `--force` 语义保证，不在
            // 这条测试的断言范围。
            .arg("--force")
            .output()
            .expect("应能运行 scripts/migrate-config.py");
        assert!(
            out.status.success(),
            "迁移脚本失败：{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let text = std::fs::read_to_string(dir.join("new.yml")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        text
    }
}
#[cfg(test)]
mod relay_tests {
    use super::*;

    #[test]
    fn relay_is_off_by_default() {
        let cfg = Config::default();
        assert!(!cfg.relay.enabled, "转推默认关");
        assert_eq!(cfg.relay.effective_bind(), "127.0.0.1:0");
    }

    #[test]
    fn relay_blank_bind_falls_back_to_loopback() {
        let mut cfg = Config::default();
        cfg.relay.bind = "   ".to_string();
        assert_eq!(cfg.relay.effective_bind(), "127.0.0.1:0");
        cfg.relay.bind = " 127.0.0.1:18080 ".to_string();
        assert_eq!(cfg.relay.effective_bind(), "127.0.0.1:18080");
    }

    #[test]
    fn relay_accepts_loopback_and_lan() {
        for bind in [
            "127.0.0.1:0",
            "127.0.0.1:18080",
            "localhost:18080",
            "192.168.1.10:18080",
            "10.0.0.5:18080",
            "[::1]:18080",
        ] {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.relay.enabled = true;
            cfg.relay.bind = bind.to_string();
            assert!(
                cfg.validate().is_ok(),
                "{bind} 应当被接受：{:?}",
                cfg.validate().err()
            );
        }
    }

    #[test]
    fn relay_rejects_public_bind() {
        for bind in ["0.0.0.0:18080", "8.8.8.8:18080", "example.com:18080"] {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.relay.enabled = true;
            cfg.relay.bind = bind.to_string();
            let err = cfg.validate().expect_err("{bind} 应当被拒");
            assert!(
                err.to_string().contains("relay.bind"),
                "错误应指向 relay.bind：{err}"
            );
        }
    }

    #[test]
    fn relay_rejects_bad_shapes() {
        for bind in ["18080", "127.0.0.1:abc", "127.0.0.1:99999", ":18080"] {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.relay.enabled = true;
            cfg.relay.bind = bind.to_string();
            assert!(cfg.validate().is_err(), "{bind} 应当被拒");
        }
    }

    #[test]
    fn disabled_relay_skips_validation() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.relay.enabled = false;
        cfg.relay.bind = "0.0.0.0:1".to_string();
        assert!(cfg.validate().is_ok(), "关掉就不校验");
    }

    #[test]
    fn relay_public_url_accepts_origin_and_trims_slash() {
        for (raw, want) in [
            ("https://vigil.example.com", "https://vigil.example.com"),
            ("https://vigil.example.com/", "https://vigil.example.com"),
            ("  http://192.168.2.38:18080/ ", "http://192.168.2.38:18080"),
            ("https://[::1]:8443", "https://[::1]:8443"),
        ] {
            let mut cfg = Config::default();
            cfg.relay.public_url = raw.to_string();
            cfg.normalize();
            assert_eq!(cfg.relay.public_url, want);
            assert!(cfg.validate().is_ok(), "{raw} 应被接受");
        }
    }

    #[test]
    fn relay_public_url_rejects_non_origin_even_when_disabled() {
        for bad in [
            "ftp://example.com",
            "example.com",
            "https://",
            "https://example.com/sub",
            "https://example.com?x=1",
            "https://user@example.com",
            "https://exa mple.com",
        ] {
            let mut cfg = Config::default();
            cfg.relay.enabled = false;
            cfg.relay.public_url = bad.to_string();
            cfg.normalize();
            let err = cfg.validate().expect_err(bad);
            assert!(
                err.to_string().contains("relay.public_url"),
                "错误应指向 relay.public_url：{err}"
            );
        }
    }
}

#[cfg(test)]
mod mtproto_tests {
    use super::*;

    fn enabled(mut cfg: Config) -> Config {
        cfg.normalize();
        cfg.mtproto.api_id = 1_234_567;
        cfg.mtproto.peer = "channel:1234567890#-1001234567890123".to_string();
        cfg
    }

    #[test]
    fn a_fully_configured_section_validates() {
        let cfg = enabled(Config::default());
        assert!(cfg.mtproto.is_enabled());
        assert!(cfg.validate().is_ok(), "填全了就该通过");
    }

    #[test]
    fn mtproto_is_off_by_default() {
        let mut cfg = Config::default();
        cfg.normalize();
        assert!(!cfg.mtproto.is_enabled(), "默认不做 MTProto 直传");
        assert_eq!(cfg.mtproto.dc_id(), 1, "DC 缺省抬到 1");
        assert_eq!(cfg.mtproto.api_id, 0);
        assert!(cfg.mtproto.peer.is_empty());
    }

    #[test]
    fn default_paths_live_under_data_dir() {
        let mut cfg = Config::default();
        cfg.normalize();
        let data = std::path::Path::new("/tmp/vigilrec-data");
        assert_eq!(cfg.mtproto.keys_path(data), data.join("telegram-keys.json"));
        assert_eq!(
            cfg.mtproto.session_path(data),
            data.join("telegram.session")
        );
        cfg.mtproto.keys_file = "  /etc/vr/keys.json ".to_string();
        cfg.mtproto.session_file = "/var/lib/vr/tg.session".to_string();
        assert_eq!(
            cfg.mtproto.keys_path(data),
            std::path::PathBuf::from("/etc/vr/keys.json"),
            "显式路径必须原样用（只去首尾空白）"
        );
        assert_eq!(
            cfg.mtproto.session_path(data),
            std::path::PathBuf::from("/var/lib/vr/tg.session")
        );
    }

    #[test]
    fn dc_id_is_clamped_to_the_five_production_dcs() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.mtproto.dc_id = 9;
        assert_eq!(cfg.mtproto.dc_id(), 5);
        cfg.mtproto.dc_id = 3;
        assert_eq!(cfg.mtproto.dc_id(), 3);
    }

    #[test]
    fn negative_api_id_and_zero_dc_are_normalized() {
        let mut cfg = Config::default();
        cfg.mtproto.api_id = -7;
        cfg.mtproto.dc_id = 0;
        cfg.normalize();
        assert_eq!(cfg.mtproto.api_id, 0);
        assert_eq!(cfg.mtproto.dc_id, 1);
    }

    #[test]
    fn enabled_mtproto_needs_both_api_id_and_peer() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.mtproto.api_id = 42;
        assert!(!cfg.mtproto.is_enabled(), "缺 peer 不算启用");
        cfg.mtproto.api_id = 0;
        cfg.mtproto.peer = "self".to_string();
        assert!(!cfg.mtproto.is_enabled(), "缺 api_id 不算启用");
    }

    #[test]
    fn disabled_mtproto_skips_validation() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.mtproto.dc_id = 99;
        cfg.mtproto.peer = "乱写".to_string();
        assert!(cfg.validate().is_ok(), "没启用就不校验");
    }

    #[test]
    fn peer_shapes_are_accepted() {
        for peer in [
            "channel:1234567890#-1001234567890123",
            "channel:1234567890",
            "user:987654321#123456789",
            "chat:42#0",
            "self",
        ] {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.mtproto.api_id = 1;
            cfg.mtproto.peer = peer.to_string();
            assert!(cfg.validate().is_ok(), "{peer} 应当被接受");
        }
    }

    #[test]
    fn bad_peer_shapes_are_rejected() {
        // 空 / 全空白 peer 不在此列：那等于「没启用直传」，`is_enabled()`
        // 已经在前面拦下，不该再走形状校验。
        for peer in ["1234567890", "group:1", "channel:abc", "channel:"] {
            let mut cfg = Config::default();
            cfg.normalize();
            cfg.mtproto.api_id = 1;
            cfg.mtproto.peer = peer.to_string();
            assert!(cfg.validate().is_err(), "{peer:?} 应当被拒");
        }
    }

    #[test]
    fn out_of_range_dc_is_rejected_when_enabled() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.mtproto.api_id = 1;
        cfg.mtproto.peer = "self".to_string();
        cfg.mtproto.dc_id = 6;
        assert!(cfg.validate().is_err(), "DC6 不存在");
        cfg.mtproto.dc_id = 5;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn mtproto_section_round_trips_through_yaml() {
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.mtproto.api_id = 1_234_567;
        cfg.mtproto.api_hash = "abcdef0123456789abcdef0123456789".to_string();
        cfg.mtproto.dc_id = 2;
        cfg.mtproto.peer = "channel:123#456".to_string();
        let yaml = serde_yaml::to_string(&cfg).expect("序列化");
        assert!(yaml.contains("mtproto:"), "{yaml}");
        let back: Config = serde_yaml::from_str(&yaml).expect("反序列化");
        assert_eq!(back.mtproto, cfg.mtproto);
    }
}
