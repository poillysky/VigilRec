//! 配置校验：拒绝非法值（范围 / 枚举 / 引用完整性）。
//!
//! 与 `normalize` 分工：normalize「填空/纠负」，validate「语义拒绝」。校验在
//! normalize 之后运行（先兜底再判）。任何一条不过即 `Err`，调用方决定是否拒绝
//! 本次热重载/启动（保持旧配置）。

use crate::model::Config;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// 校验错误（带字段路径，便于前端/日志定位）。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ValidateError {
    #[error("字段 `{path}` 取值非法：{msg}")]
    Invalid { path: String, msg: String },
}

impl ValidateError {
    fn new(path: impl Into<String>, msg: impl Into<String>) -> Self {
        ValidateError::Invalid {
            path: path.into(),
            msg: msg.into(),
        }
    }
}

/// 词法归一后是否就是文件系统根目录：`/`、`/tmp/..`、`/..` 等写法都要拦住
/// （只看 `Path::parent().is_none()` 会被 `..` 绕过）。
fn is_filesystem_root(raw: &str) -> bool {
    use std::path::{Component, Path, PathBuf};
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut norm = PathBuf::new();
    for c in Path::new(trimmed).components() {
        match c {
            Component::Prefix(p) => norm.push(Component::Prefix(p)),
            Component::RootDir => norm.push(Component::RootDir),
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            Component::Normal(s) => norm.push(s),
        }
    }
    let mut has_root = false;
    for c in norm.components() {
        match c {
            Component::RootDir | Component::Prefix(_) => has_root = true,
            _ => return false,
        }
    }
    has_root
}

/// 代理 URL 校验（对齐 `refs/screc/crates/screc-core/src/utils.rs`
/// `validate_proxy_url`）：scheme 只允许 `http` / `https` / `socks5`。
///
/// 与参考实现的差异（刻意加强）：这里额外拒绝「只有 scheme 没有 host」的串
/// （如 `http://`），否则会在建连时才发现，晚于配置校验点。
fn validate_proxy_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "缺少 scheme，应为 http/https/socks5://host:port".to_string())?;
    if !matches!(scheme, "http" | "https" | "socks5") {
        return Err(format!(
            "不支持的代理协议: {scheme}。支持: http, https, socks5"
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    // 去掉 userinfo 后必须有 host:port
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host == ":" {
        return Err("代理缺少 host:port".to_string());
    }
    Ok(())
}

impl Config {
    /// 校验配置；返回首个错误。
    pub fn validate(&self) -> Result<(), ValidateError> {
        self.validate_rpc()?;
        self.validate_log()?;
        self.validate_relay()?;
        self.validate_tiering()?;
        self.validate_output()?;
        self.validate_recorder()?;
        self.validate_net()?;
        self.validate_record()?;
        self.validate_monitor()?;
        self.validate_observe()?;
        self.validate_update()?;
        self.validate_plugins()?;
        self.validate_agora()?;
        self.validate_mtproto()?;
        self.validate_platforms()?;
        self.validate_profiles()?;
        Ok(())
    }

    fn validate_rpc(&self) -> Result<(), ValidateError> {
        if self.rpc.bind.trim().is_empty() {
            return Err(ValidateError::new("rpc.bind", "监听地址不得为空"));
        }
        Ok(())
    }

    fn validate_log(&self) -> Result<(), ValidateError> {
        // `dir` 允许为空（只输出控制台），但非空时不能是根目录：
        // `cleanup_old_logs` 会按 mtime 删该目录下的 `*.log`，
        // 指到 `/` 或 `C:\` 就是删系统文件。
        let d = self.log.dir.trim();
        if d.is_empty() {
            return Ok(());
        }
        let p = std::path::Path::new(d);
        if p.parent().is_none() {
            return Err(ValidateError::new(
                "log.dir",
                "不能指向文件系统根目录（启动时会按 mtime 清理 *.log）",
            ));
        }
        if self.log.keep_files == 0 {
            return Err(ValidateError::new(
                "log.keep_files",
                "必须大于 0（0 会在启动时删掉包括当前文件在内的全部日志）",
            ));
        }
        Ok(())
    }

    /// 转推端点（`16-L7接入层` §12.2）。
    ///
    /// 转推是**无鉴权**的裸 FLV 流：播放器 `<video>` 与 ffplay 都不能带自定义
    /// 头，端点本身没法鉴权。所以监听地址必须是回环或内网——绑到公网网卡等于
    /// 把主播画面公开给任何扫到这个端口的人。
    fn validate_relay(&self) -> Result<(), ValidateError> {
        // public_url 任何时候非空都校验：先配好反代再开转发是常见顺序，
        // 不该等到开启那一刻才发现地址写错。
        let public_url = self.relay.public_url.trim();
        if !public_url.is_empty() {
            let rest = public_url
                .strip_prefix("https://")
                .or_else(|| public_url.strip_prefix("http://"));
            let Some(rest) = rest else {
                return Err(ValidateError::new(
                    "relay.public_url",
                    "必须以 http:// 或 https:// 开头",
                ));
            };
            if rest.is_empty()
                || rest.contains('/')
                || rest.contains('?')
                || rest.contains('#')
                || rest.contains('@')
                || rest.chars().any(|c| {
                    c.is_whitespace()
                        || c.is_control()
                        || !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
                })
            {
                return Err(ValidateError::new(
                    "relay.public_url",
                    "只填写源地址（如 https://vigil.example.com），不要带路径或查询串",
                ));
            }
        }
        if !self.relay.enabled {
            return Ok(());
        }
        let bind = self.relay.effective_bind();
        let host = match bind.rsplit_once(':') {
            Some((h, port)) => {
                if port.parse::<u16>().is_err() {
                    return Err(ValidateError::new("relay.bind", "端口不是 0..65535 的整数"));
                }
                h.trim_matches(['[', ']'])
            }
            None => {
                return Err(ValidateError::new(
                    "relay.bind",
                    "必须是 host:port 形式（如 127.0.0.1:18080）",
                ))
            }
        };
        if host.is_empty() {
            return Err(ValidateError::new("relay.bind", "缺少主机地址"));
        }
        if !is_private_host(host) {
            return Err(ValidateError::new(
                "relay.bind",
                "只允许回环或内网地址（转推端点无鉴权，绑到公网等于公开主播画面）",
            ));
        }
        Ok(())
    }

    fn validate_tiering(&self) -> Result<(), ValidateError> {
        let t = &self.tiering;
        if !t.is_enabled() {
            return Ok(());
        }
        let cold = t.cold_root();
        if is_filesystem_root(cold) {
            return Err(ValidateError::new(
                "tiering.cold_root",
                "不能指向文件系统根目录（迁移会把成品直接铺在根下）",
            ));
        }
        // 冷区必须在热区之外：同一棵树里「迁移」只是原地改名，
        // `place` 的 `unique_dest` 会不断加后缀，越迁文件越多。
        if crate::normalize::same_path(cold, &self.output.archive) {
            return Err(ValidateError::new(
                "tiering.cold_root",
                "不能与 output.archive 相同（冷热同区时迁移无意义）",
            ));
        }
        Ok(())
    }

    fn validate_output(&self) -> Result<(), ValidateError> {
        // container 归一化为 mp4，不允许别的值（红线：零转码统一 mp4）。
        if self.output.container != "mp4" {
            return Err(ValidateError::new(
                "output.container",
                "恒为 mp4（项目只产 mp4，不设转封装开关）",
            ));
        }
        if self.output.staging.trim().is_empty() || self.output.archive.trim().is_empty() {
            return Err(ValidateError::new(
                "output",
                "staging / archive 目录不得为空",
            ));
        }
        for (label, dir) in [
            ("output.staging", self.output.staging.as_str()),
            ("output.archive", self.output.archive.as_str()),
        ] {
            if is_filesystem_root(dir) {
                return Err(ValidateError::new(
                    label,
                    "不能指向文件系统根目录（会直接把文件铺在根下）",
                ));
            }
        }
        for (i, root) in self.output.staging_roots.iter().enumerate() {
            if is_filesystem_root(root) {
                return Err(ValidateError::new(
                    format!("output.staging_roots[{i}]"),
                    "不能指向文件系统根目录",
                ));
            }
        }
        // 时间轴口径只有两档（`docs/03` §4.0）：写错一个字母就等于悄悄换了成品
        // 时间轴语义，必须报错而不是回落默认值。
        match self.output.archive_merge_timeline.trim() {
            "preserved" | "compressed" => {}
            other => {
                return Err(ValidateError::new(
                    "output.archive_merge_timeline",
                    format!("只允许 preserved / compressed，实得 {other:?}"),
                ))
            }
        }
        Ok(())
    }

    fn validate_recorder(&self) -> Result<(), ValidateError> {
        let r = &self.recorder;
        if r.interval <= 0 {
            return Err(ValidateError::new("recorder.interval", "必须 > 0"));
        }
        if r.max_concurrent <= 0 {
            return Err(ValidateError::new("recorder.max_concurrent", "必须 > 0"));
        }
        if r.max_duration < 0 {
            return Err(ValidateError::new(
                "recorder.max_duration",
                "不得为负（0=不分割）",
            ));
        }
        if r.min_valid_duration < 0.0 {
            return Err(ValidateError::new(
                "recorder.min_valid_duration",
                "不得为负（0=不判定）",
            ));
        }
        if r.start_gate_seconds < 0 {
            return Err(ValidateError::new(
                "recorder.start_gate_seconds",
                "不得为负",
            ));
        }
        Ok(())
    }

    /// 域 Profile 校验（07§4）：水位必须 `0 < stop < warn <= 100`（红线：OOS 保护
    /// 必须能在告警之后、而不是之前触发），存储根不得是相对空串，域类型只允许两个值。
    fn validate_profiles(&self) -> Result<(), ValidateError> {
        if !self
            .profiles
            .contains_key(crate::profile::DEFAULT_PROFILE_ID)
        {
            return Err(ValidateError::new(
                "profiles",
                "必须存在 default profile（房间未指定时的兜底）",
            ));
        }
        for (name, p) in &self.profiles {
            if name.trim().is_empty() {
                return Err(ValidateError::new("profiles", "profile 名不得为空"));
            }
            let w = &p.disk_watermark;
            if w.warn_pct <= 0 || w.warn_pct > 100 {
                return Err(ValidateError::new(
                    format!("profiles.{name}.disk_watermark.warn_pct"),
                    "必须在 1..=100",
                ));
            }
            if w.stop_pct <= 0 || w.stop_pct >= w.warn_pct {
                return Err(ValidateError::new(
                    format!("profiles.{name}.disk_watermark.stop_pct"),
                    "必须 > 0 且 < warn_pct（OOS 保护须晚于告警触发）",
                ));
            }
            if w.reserve_bytes < 0 {
                return Err(ValidateError::new(
                    format!("profiles.{name}.disk_watermark.reserve_bytes"),
                    "不得为负（红线 10：预留缓冲不可被侵占）",
                ));
            }
            if p.retention.max_retain_days < 0
                || p.retention.max_total_gb < 0
                || p.retention.max_items < 0
            {
                return Err(ValidateError::new(
                    format!("profiles.{name}.retention"),
                    "各维度不得为负（0=不限）",
                ));
            }
            if p.poll_base_sec < 0 {
                return Err(ValidateError::new(
                    format!("profiles.{name}.poll_base_sec"),
                    "不得为负（0=沿用 recorder.interval）",
                ));
            }
            if p.probe_budget.max_inflight < 0 || p.probe_budget.min_interval_ms < 0 {
                return Err(ValidateError::new(
                    format!("profiles.{name}.probe_budget"),
                    "不得为负（0=沿用默认）",
                ));
            }
            // 平台代理腿：非空时必须能被解析成合法代理 URL（scheme 白名单）。
            for (plat, group) in &p.platform_proxies {
                for (leg_name, url) in [
                    ("api", &group.api),
                    ("cdn", &group.cdn),
                    ("browse", &group.browse),
                    ("upload", &group.upload),
                ] {
                    if url.is_empty() {
                        continue;
                    }
                    validate_proxy_url(url).map_err(|msg| {
                        ValidateError::new(
                            format!("profiles.{name}.platform_proxies.{plat}.{leg_name}"),
                            msg,
                        )
                    })?;
                }
            }
            // 平台级覆盖：0 = 跟随通用，负数没有语义（会被 `poll_base_sec_for`
            // 当成「未覆盖」静默吞掉，用户填 -5 看到的是「没生效」）。
            for (plat, ov) in &p.platform_overrides {
                for (key, v) in [
                    ("poll_base_sec", ov.poll_base_sec),
                    ("probe_max_inflight", ov.probe_max_inflight),
                    ("probe_min_interval_ms", ov.probe_min_interval_ms),
                ] {
                    if v < 0 {
                        return Err(ValidateError::new(
                            format!("profiles.{name}.platform_overrides.{plat}.{key}"),
                            "不得为负（0=跟随通用配置）",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_net(&self) -> Result<(), ValidateError> {
        if !matches!(
            self.net.browser_profile.as_str(),
            "chrome" | "safari" | "firefox"
        ) {
            return Err(ValidateError::new(
                "net.browser_profile",
                "只允许 chrome / safari / firefox",
            ));
        }
        if self.net.limits.per_host_rps <= 0 {
            return Err(ValidateError::new("net.limits.per_host_rps", "必须 > 0"));
        }
        // per_platform_rps=0 是合法的「不设平台级闸」（08§5.3），负数非法。
        if self.net.limits.per_platform_rps < 0 {
            return Err(ValidateError::new(
                "net.limits.per_platform_rps",
                "不得为负（0 表示不设平台级闸）",
            ));
        }
        if self.net.limits.global_concurrency <= 0 {
            return Err(ValidateError::new(
                "net.limits.global_concurrency",
                "必须 > 0",
            ));
        }
        // 四腿代理 URL（22§7 门禁②：`ftp://` 必须在这里被拒，而不是等到建连）。
        for (name, url) in [
            ("api", &self.net.proxies.api),
            ("cdn", &self.net.proxies.cdn),
            ("browse", &self.net.proxies.browse),
            ("upload", &self.net.proxies.upload),
        ] {
            let t = url.trim();
            if t.is_empty() {
                continue;
            }
            validate_proxy_url(t).map_err(|e| {
                ValidateError::new(format!("net.proxies.{name}"), format!("代理地址非法：{e}"))
            })?;
        }
        // 分腿认证必须成对：只填用户名会被当成空密码去认证，代理回 407，
        // 而 407 按降级链不降级，表现为「代理一直连不上但换 URL 也没用」。
        for (name, cred) in [
            ("api", &self.net.proxy_auth.api),
            ("cdn", &self.net.proxy_auth.cdn),
            ("browse", &self.net.proxy_auth.browse),
            ("upload", &self.net.proxy_auth.upload),
        ] {
            let has_user = !cred.username.trim().is_empty();
            let has_pass = !cred.password.is_empty();
            if has_user != has_pass {
                return Err(ValidateError::new(
                    format!("net.proxy_auth.{name}"),
                    "username 与 password 必须同时提供",
                ));
            }
        }
        if !matches!(self.net.proxy_fallback.as_str(), "direct" | "fail") {
            return Err(ValidateError::new(
                "net.proxy_fallback",
                "只允许 direct / fail",
            ));
        }
        Ok(())
    }

    fn validate_record(&self) -> Result<(), ValidateError> {
        let r = &self.record;
        if r.poll_interval_ms <= 0 {
            return Err(ValidateError::new("record.poll_interval_ms", "必须 > 0"));
        }
        if r.empty_round_limit <= 0 || r.pending_limit <= 0 || r.segment_fail_limit <= 0 {
            return Err(ValidateError::new(
                "record",
                "empty_round_limit / pending_limit / segment_fail_limit 必须 > 0",
            ));
        }
        if r.write_queue <= 0 {
            return Err(ValidateError::new("record.write_queue", "必须 > 0"));
        }
        if r.segment_timeout_sec <= 0 {
            return Err(ValidateError::new("record.segment_timeout_sec", "必须 > 0"));
        }
        Ok(())
    }

    fn validate_monitor(&self) -> Result<(), ValidateError> {
        if self.monitor.disk_min_free_gb < 0 {
            return Err(ValidateError::new("monitor.disk_min_free_gb", "不得为负"));
        }
        Ok(())
    }

    /// `observe` 段：路径必须是绝对路径形态、标签长度不能为 0。
    ///
    /// `metrics_path` 只接受以 `/` 开头的绝对路径：写成 `metrics` 时 axum 的
    /// 路由匹配不到，表现为「配置看起来对，但 curl 404」，比直接报错难查。
    fn validate_observe(&self) -> Result<(), ValidateError> {
        let p = self.observe.metrics_path.trim();
        if p.is_empty() {
            return Err(ValidateError::new("observe.metrics_path", "不得为空"));
        }
        if !p.starts_with('/') {
            return Err(ValidateError::new(
                "observe.metrics_path",
                "必须以 / 开头（路由按绝对路径匹配）",
            ));
        }
        if p.contains(char::is_whitespace) {
            return Err(ValidateError::new("observe.metrics_path", "不得含空白字符"));
        }
        // 0 会让 room 标签退化成空串，整族指标被 Prometheus 拒收。
        if self.observe.room_label_len == 0 {
            return Err(ValidateError::new(
                "observe.room_label_len",
                "必须大于 0（0 会让 room 标签变成空串）",
            ));
        }
        Ok(())
    }

    /// `update.*` 是唯一会改写自身二进制的配置，四项都要在启动时判死，
    /// 而不是等用户点「检查更新」才在请求里报错。
    ///
    /// `manifest_url` 与 `ffmpeg_mirror` 走 [`crate::security::validate_outbound_url`]：
    /// 出站地址写错（`file://`、少了 scheme）在这里报，比在下载线程里报能定位得多。
    fn validate_update(&self) -> Result<(), ValidateError> {
        let tools = self.update.tools_dir.trim();
        if tools.is_empty() {
            return Err(ValidateError::new(
                "update.tools_dir",
                "不得为空（ffmpeg 三件套与 ffmpeg-build.json 都放这里）",
            ));
        }
        // 绝对路径可以（用户可能把 tools 放到独立盘），相对路径不许上跳：
        // `../` 拼在下载落盘路径里就是往仓库外写文件。
        if tools.contains("..") {
            return Err(ValidateError::new(
                "update.tools_dir",
                "不得包含 ..（下载落盘路径直接拼在该目录下）",
            ));
        }
        if !self.update.manifest_url.trim().is_empty() {
            crate::security::validate_outbound_url(&self.update.manifest_url).map_err(|e| {
                ValidateError::new("update.manifest_url", format!("出站地址非法：{e}"))
            })?;
        }
        if !self.update.ffmpeg_mirror.trim().is_empty() {
            crate::security::validate_outbound_url(&self.update.ffmpeg_mirror).map_err(|e| {
                ValidateError::new("update.ffmpeg_mirror", format!("出站地址非法：{e}"))
            })?;
        }
        Ok(())
    }

    /// `plugins.*`：索引地址只在非空时校验出站协议，空 = 离线只用内置清单。
    fn validate_plugins(&self) -> Result<(), ValidateError> {
        if !self.plugins.index_url.trim().is_empty() {
            crate::security::validate_outbound_url(&self.plugins.index_url).map_err(|e| {
                ValidateError::new("plugins.index_url", format!("出站地址非法：{e}"))
            })?;
        }
        Ok(())
    }

    fn validate_agora(&self) -> Result<(), ValidateError> {
        // uid 为数字字符串（or "0"）；允许空由 normalize 兜成 "0"。
        if !self.agora.uid.is_empty() && !self.agora.uid.chars().all(|c| c.is_ascii_digit()) {
            return Err(ValidateError::new("agora.uid", "必须是数字字符串"));
        }
        Ok(())
    }

    /// Telegram MTProto 段（`18§6.3` / N-7）。
    ///
    /// 只在 `is_enabled()`（`api_id > 0` 且 `peer` 非空）时检查——默认段
    /// 什么都不配是最常见状态，不该因为「DC 没填」这种理由拒绝启动。
    fn validate_mtproto(&self) -> Result<(), ValidateError> {
        let m = &self.mtproto;
        if !m.is_enabled() {
            return Ok(());
        }
        if m.dc_id == 0 || m.dc_id > 5 {
            return Err(ValidateError::new(
                "mtproto.dc_id",
                "DC 编号必须在 1..=5（Telegram 只有五个生产 DC）",
            ));
        }
        let peer = m.peer.trim();
        if peer.is_empty() {
            return Err(ValidateError::new("mtproto.peer", "缺少目标 peer"));
        }
        // `channel:id#access_hash` / `user:id#hash` / `chat:id#hash` / `self`。
        // 不带 `#` 的 channel/user/chat 也放行——`access_hash` 可以先不填，
        // 上传会在 `sendMedia` 阶段回 `PEER_ID_INVALID`，比配置阶段拒绝更明确。
        if peer != "self" {
            let (kind, rest) = match peer.split_once(':') {
                Some((k, r)) => (k, r),
                None => return Err(ValidateError::new(
                    "mtproto.peer",
                    "必须是 channel:<id>[#<hash>] / user:<id>[#<hash>] / chat:<id>[#<hash>] / self",
                )),
            };
            if !matches!(kind, "channel" | "user" | "chat") {
                return Err(ValidateError::new(
                    "mtproto.peer",
                    format!("未知 peer 类型 {kind}，支持 channel/user/chat/self"),
                ));
            }
            let id = rest.split('#').next().unwrap_or("");
            if id.parse::<i64>().is_err() {
                return Err(ValidateError::new(
                    "mtproto.peer",
                    "peer id 必须是十进制整数",
                ));
            }
        }
        Ok(())
    }

    fn validate_platforms(&self) -> Result<(), ValidateError> {
        for (name, p) in &self.platforms_cfg {
            if name.trim().is_empty() {
                return Err(ValidateError::new("platforms_cfg", "平台名不得为空"));
            }
            // extra 键值不得为空键。
            if p.extra.keys().any(|k| k.trim().is_empty()) {
                return Err(ValidateError::new(
                    format!("platforms_cfg.{name}.extra"),
                    "extra 不得含空键",
                ));
            }
        }
        Ok(())
    }
}

/// 配置的结构性指纹：用于热重载时判断「是否变了」以及 diff 摘要。
///
/// 对剔除凭据后的可比较字段做稳定哈希，避免把 token/cookie 明文塞进日志。
pub fn structural_fingerprint(cfg: &Config) -> u64 {
    let mut h = DefaultHasher::new();
    // 只哈希结构性/可公开字段（凭据不参与，见 mask）。
    cfg.recorder.interval.hash(&mut h);
    cfg.recorder.max_concurrent.hash(&mut h);
    cfg.recorder.max_duration.hash(&mut h);
    cfg.recorder.max_size_mb.hash(&mut h);
    cfg.recorder.file_template.hash(&mut h);
    cfg.record.poll_interval_ms.hash(&mut h);
    cfg.record.empty_round_limit.hash(&mut h);
    cfg.output.staging.hash(&mut h);
    cfg.output.staging_roots.hash(&mut h);
    cfg.output.archive.hash(&mut h);
    cfg.output.archive_merge_enabled.hash(&mut h);
    cfg.net.browser_profile.hash(&mut h);
    cfg.net.limits.per_host_rps.hash(&mut h);
    cfg.net.limits.per_platform_rps.hash(&mut h);
    // 代理腿参与指纹：改代理必须被判定为「变了」才会触发热加载（PX-2）。
    // 哈希的是**脱敏后**的串——指纹只用于比较是否相同，不需要也不该含凭据。
    cfg.net.proxies.api.hash(&mut h);
    cfg.net.proxies.cdn.hash(&mut h);
    cfg.net.proxies.browse.hash(&mut h);
    cfg.net.proxies.upload.hash(&mut h);
    cfg.net.proxy_fallback.hash(&mut h);
    cfg.net.proxy_backups.hash(&mut h);
    cfg.net.periodic_probe.hash(&mut h);
    // 认证只哈希「有没有」，不哈希内容：只改密码也该触发重建，但密码本身
    // 不进哈希输入（结构性指纹会被写进日志与 `/api/config` 的 diff 摘要）。
    cfg.net.proxy_auth.api.is_empty().hash(&mut h);
    cfg.net.proxy_auth.cdn.is_empty().hash(&mut h);
    cfg.net.proxy_auth.browse.is_empty().hash(&mut h);
    cfg.net.proxy_auth.upload.is_empty().hash(&mut h);
    cfg.rooms.len().hash(&mut h);
    for r in &cfg.rooms {
        r.platform.hash(&mut h);
        r.url.hash(&mut h);
        r.is_enabled().hash(&mut h);
    }
    h.finish()
}

/// 是否回环或内网地址。
///
/// 只做字面判断，不做 DNS 解析：`bind` 是要绑的本地地址，解析域名绑上去的
/// 是解析结果而不是域名，用户写域名本身就说明他没想清楚要绑哪个网卡。
fn is_private_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        },
        Err(_) => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::from_str;

    #[test]
    fn default_config_is_valid() {
        let mut c = Config::default();
        c.normalize();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn rejects_bad_container() {
        let mut c = from_str("output:\n  container: mkv\n").unwrap();
        c.normalize();
        assert!(c.validate().is_err());
    }

    /// 时间轴口径只有 `preserved` / `compressed` 两档：写错必须报错，不能悄悄回落
    /// 默认值（那等于静默换掉成品时间轴语义）。
    #[test]
    fn rejects_bad_archive_merge_timeline() {
        for ok in ["preserved", "compressed"] {
            let mut c = Config::default();
            c.output.archive_merge_timeline = ok.into();
            c.normalize();
            assert!(c.validate().is_ok(), "{ok} 应通过");
        }
        let mut c = from_str("output:\n  archive_merge_timeline: compressd\n").unwrap();
        c.normalize();
        let e = c.validate().unwrap_err();
        let msg = format!("{e}");
        assert!(msg.contains("archive_merge_timeline"), "{msg}");
        assert!(msg.contains("preserved"), "{msg}");
    }

    #[test]
    fn rejects_staging_root_at_filesystem_root() {
        let mut c = from_str("output:\n  staging_roots:\n    - \"/\"\n").unwrap();
        c.normalize();
        let e = c.validate().unwrap_err();
        assert!(format!("{e}").contains("staging_roots"), "{e}");
    }

    #[test]
    fn rejects_staging_and_archive_at_filesystem_root() {
        for key in ["staging", "archive"] {
            let mut c = from_str(&format!("output:\n  {key}: \"/\"\n")).unwrap();
            c.normalize();
            let e = c.validate().unwrap_err();
            assert!(format!("{e}").contains(key), "{e}");
        }
    }

    #[test]
    fn rejects_root_disguised_with_parent_segments() {
        for key in ["staging", "archive"] {
            let mut c = from_str(&format!("output:\n  {key}: \"/tmp/..\"\n")).unwrap();
            c.normalize();
            assert!(c.validate().is_err(), "{key} = /tmp/.. 应被拒");
        }
        let mut c = from_str("output:\n  staging_roots:\n    - \"/tmp/..\"\n").unwrap();
        c.normalize();
        assert!(c.validate().is_err(), "staging_roots 的 /tmp/.. 应被拒");
    }

    #[test]
    fn rejects_bad_browser_profile() {
        let mut c = from_str("net:\n  browser_profile: ie\n").unwrap();
        c.normalize();
        let e = c.validate().unwrap_err();
        assert!(format!("{e}").contains("browser_profile"));
    }

    /// PX-1：`ftp://` 必须在配置校验期就被拒（22§7 门禁②），而不是等到建连。
    #[test]
    fn rejects_unsupported_proxy_scheme() {
        let mut c = from_str("net:\n  proxies:\n    cdn: \"ftp://127.0.0.1:21\"\n").unwrap();
        c.normalize();
        let e = c.validate().unwrap_err();
        let msg = format!("{e}");
        assert!(msg.contains("net.proxies.cdn"), "{msg}");
        assert!(msg.contains("不支持的代理协议"), "{msg}");
    }

    #[test]
    fn accepts_valid_proxy_schemes() {
        for url in [
            "http://127.0.0.1:8080",
            "https://proxy.local:443",
            "socks5://user:pass@127.0.0.1:1080",
        ] {
            let mut c = Config::default();
            c.net.proxies.cdn = url.into();
            c.normalize();
            assert!(c.validate().is_ok(), "{url} 应通过");
        }
    }

    /// 认证必须成对：只填用户名会被当成空密码，代理回 407 且不降级。
    #[test]
    fn rejects_half_filled_proxy_auth() {
        let mut c = Config::default();
        c.net.proxies.api = "socks5://127.0.0.1:1080".into();
        c.net.proxy_auth.api.username = "alice".into();
        c.normalize();
        let msg = format!("{}", c.validate().unwrap_err());
        assert!(msg.contains("net.proxy_auth.api"), "{msg}");
        assert!(msg.contains("同时提供"), "{msg}");

        c.net.proxy_auth.api.password = "s3cr3t".into();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn rejects_unknown_fallback_policy() {
        let mut c = Config::default();
        c.net.proxy_fallback = "maybe".into();
        c.normalize();
        let msg = format!("{}", c.validate().unwrap_err());
        assert!(msg.contains("proxy_fallback"), "{msg}");
    }

    /// PX-2 前置：改代理必须改变结构性指纹，否则热加载不会触发。
    #[test]
    fn fingerprint_changes_when_proxy_changes() {
        let mut a = Config::default();
        a.normalize();
        let mut b = a.clone();
        assert_eq!(structural_fingerprint(&a), structural_fingerprint(&b));
        b.net.proxies.cdn = "socks5://127.0.0.1:1080".into();
        assert_ne!(structural_fingerprint(&a), structural_fingerprint(&b));

        let mut c = a.clone();
        c.net.proxy_fallback = "fail".into();
        assert_ne!(structural_fingerprint(&a), structural_fingerprint(&c));
    }

    /// PX-5：分腿凭据必须在 `masked()` 里整段掩码。
    #[test]
    fn proxy_auth_is_masked() {
        let mut c = Config::default();
        c.net.proxies.api = "socks5://proxy.local:1080".into();
        c.net.proxy_auth.api.username = "alice".into();
        c.net.proxy_auth.api.password = "s3cr3t".into();
        let m = c.masked();
        assert_eq!(m.net.proxy_auth.api.username, crate::mask::MASK);
        assert_eq!(m.net.proxy_auth.api.password, crate::mask::MASK);
        assert!(!format!("{m:?}").contains("s3cr3t"));
    }

    #[test]
    fn fingerprint_changes_on_structural_edit() {
        let mut a = Config::default();
        a.normalize();
        let mut b = a.clone();
        assert_eq!(structural_fingerprint(&a), structural_fingerprint(&b));
        b.recorder.max_concurrent += 1;
        assert_ne!(structural_fingerprint(&a), structural_fingerprint(&b));
    }
}
