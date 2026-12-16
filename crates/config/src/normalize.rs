//! 配置归一化：补默认值、兜底非法值。与旧 Go `Config.normalize()` 行为一致。
//!
//! 触发时机：`load()` 反序列化后立即调用；运行期热重载同样在解析后调用。
//! 原则：只「填空 / 纠负数」，不覆盖合法值；不在此做范围拒绝（那是 `validate.rs` 的活）。

use crate::model::Config;

impl Config {
    /// 对外暴露的归一化入口。
    pub fn normalize(&mut self) {
        self.rpc_normalize();
        self.log_normalize();
        self.output_normalize();
        self.tiering_normalize();
        self.relay_normalize();
        self.recorder_normalize();
        self.net_normalize();
        self.record_normalize();
        self.post_normalize();
        self.monitor_normalize();
        self.alert_normalize();
        self.observe_normalize();
        self.update_normalize();
        self.agora_normalize();
        self.mtproto_normalize();
        self.profiles_normalize();
        self.platforms_normalize();
    }

    /// 把默认裸命令名 `ffmpeg` / `ffprobe` 解析到 `update.tools_dir` 下的副本。
    ///
    /// 部署脚本（`scripts/fetch-ffmpeg.sh`）把二进制装到 `tools/`，但默认配置写的是
    /// `ffmpeg`（依赖 PATH）。若 PATH 里没有而 `tools/` 有，启动后第一次调用会报
    /// not found。这里只在「用户保留默认裸名 + tools 目录确实有该文件」时改写为
    /// 绝对路径；显式配置的路径/命令名一律不动。
    pub fn resolve_tools(&mut self, config_dir: Option<&std::path::Path>) {
        let raw = self.update.tools_dir.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        let raw_path = std::path::PathBuf::from(&raw);
        if raw_path.is_absolute() {
            candidates.push(raw_path);
        } else {
            if let Some(dir) = config_dir {
                if !dir.as_os_str().is_empty() {
                    candidates.push(dir.join(&raw));
                }
            }
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push(cwd.join(&raw));
            }
        }
        let Some(dir) = candidates.into_iter().find(|p| p.is_dir()) else {
            return;
        };
        let find = |name: &str| -> Option<String> {
            for candidate in [dir.join(name), dir.join(format!("{name}.exe"))] {
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            None
        };
        if self.recorder.ffmpeg_path == "ffmpeg" {
            if let Some(p) = find("ffmpeg") {
                self.recorder.ffmpeg_path = p;
            }
        }
        if self.recorder.ffprobe_path == "ffprobe" {
            if let Some(p) = find("ffprobe") {
                self.recorder.ffprobe_path = p;
            }
        }
    }

    /// 平台参数统一：旧版画质字段 `extra.preferred_resolution` 迁移到统一
    /// 规范键 `extra.quality`（先写先赢，已有新键时不覆盖）。
    fn platforms_normalize(&mut self) {
        for p in self.platforms_cfg.values_mut() {
            if let Some(old) = p.extra.remove("preferred_resolution") {
                p.extra.entry("quality".to_string()).or_insert(old);
            }
        }
    }

    /// Telegram MTProto 段归一（`18§6.3`）。
    ///
    /// `dc_id = 0` 抬到 1 而不是报错：0 只是「没填」，而 DC1 是默认入口；
    /// 真正的范围检查在 `validate_mtproto` 里（它会拒 6 及以上）。
    /// `api_id` 为负同样抬到 0（0 = 未注册，是合法状态）。
    fn mtproto_normalize(&mut self) {
        let m = &mut self.mtproto;
        if m.api_id < 0 {
            m.api_id = 0;
        }
        if m.dc_id == 0 {
            m.dc_id = 1;
        }
    }

    /// 域 Profile 归一（07§4.1）：保证 `default` 恒存在，且各 profile 的
    /// 水位/打码半径/探测预算落在合法区间。域策略是横切关注点，这里只做兜底，
    /// 不做域间继承（继承在 `profile::Config::resolve_profile` 里展开全局段）。
    fn profiles_normalize(&mut self) {
        self.profiles
            .entry(crate::profile::DEFAULT_PROFILE_ID.to_string())
            .or_default();

        // 每个平台一份完整 profile：以 `default` 为模板，吸收旧
        // `platform_overrides`。生成后清空平台 profile 里的覆盖表，避免
        // 「profile 本身已按平台独立」又被旧覆盖二次改写。
        let default = self
            .profiles
            .get(crate::profile::DEFAULT_PROFILE_ID)
            .cloned()
            .unwrap_or_default();
        let platforms: std::collections::BTreeSet<String> = self
            .platforms_cfg
            .keys()
            .cloned()
            .chain(self.rooms.iter().map(|r| r.platform.clone()))
            .collect();
        for platform in platforms {
            if self.profiles.contains_key(&platform) {
                continue;
            }
            let mut p = default.clone();
            if let Some(ov) = default.platform_overrides.get(&platform) {
                if let Some(kind) = ov.kind {
                    p.kind = kind;
                }
                if ov.poll_base_sec > 0 {
                    p.poll_base_sec = ov.poll_base_sec;
                }
                if !ov.storage_root.trim().is_empty() {
                    p.storage_root = ov.storage_root.clone();
                }
                if ov.probe_max_inflight > 0 {
                    p.probe_budget.max_inflight = ov.probe_max_inflight;
                }
                if ov.probe_min_interval_ms > 0 {
                    p.probe_budget.min_interval_ms = ov.probe_min_interval_ms;
                }
            }
            p.platform_overrides.clear();
            self.profiles.insert(platform, p);
        }

        for p in self.profiles.values_mut() {
            let w = &mut p.disk_watermark;
            if w.warn_pct <= 0 {
                w.warn_pct = 15;
            }
            if w.warn_pct > 100 {
                w.warn_pct = 100;
            }
            if w.stop_pct <= 0 {
                w.stop_pct = 5;
            }
            if w.stop_pct > 100 {
                w.stop_pct = 100;
            }
            // stop 必须严格小于 warn，否则「告警」永远先于「停录」失效。
            if w.stop_pct >= w.warn_pct {
                w.stop_pct = (w.warn_pct / 3).max(1);
            }
            if w.reserve_bytes < 0 {
                w.reserve_bytes = 0;
            }
            if p.nsfw_guard.blur_radius < 0 {
                p.nsfw_guard.blur_radius = 0;
            }
            // 平台级覆盖：负数一律归 0（= 跟随通用）。0 本身合法且有意义，
            // 不能像水位那样「<=0 就填默认」——那会把「跟随通用」改写成固定值。
            for ov in p.platform_overrides.values_mut() {
                for v in [
                    &mut ov.poll_base_sec,
                    &mut ov.probe_max_inflight,
                    &mut ov.probe_min_interval_ms,
                ] {
                    if *v < 0 {
                        *v = 0;
                    }
                }
            }
            if p.probe_budget.max_inflight < 0 {
                p.probe_budget.max_inflight = 0;
            }
            if p.probe_budget.min_interval_ms < 0 {
                p.probe_budget.min_interval_ms = 0;
            }
            if p.poll_base_sec < 0 {
                p.poll_base_sec = 0;
            }
            if p.retention.max_retain_days < 0 {
                p.retention.max_retain_days = 0;
            }
            if p.retention.max_total_gb < 0 {
                p.retention.max_total_gb = 0;
            }
            if p.retention.max_items < 0 {
                p.retention.max_items = 0;
            }
        }
    }

    fn rpc_normalize(&mut self) {
        if self.rpc.bind.is_empty() {
            self.rpc.bind = ":18080".into();
        }
    }

    /// 日志段兜底。`dir` 空串是合法值（只输出控制台），不补默认；
    /// 但 `keep_files` 为 0 会让 `cleanup_old_logs` 把所有历史日志删光，
    /// 包括当次启动正在写的那份，所以钳到至少 1。
    fn log_normalize(&mut self) {
        if self.log.keep_files == 0 {
            self.log.keep_files = 10;
        }
    }

    fn output_normalize(&mut self) {
        if self.output.staging.is_empty() {
            self.output.staging = "./media/staging".into();
        }
        // 多根：去空白、丢空串、按出现顺序去重（重复根会让哈希把房间集中到同一块盘）。
        let mut roots: Vec<String> = Vec::with_capacity(self.output.staging_roots.len());
        for root in &self.output.staging_roots {
            let t = root.trim();
            if t.is_empty() || roots.iter().any(|r| r == t) {
                continue;
            }
            roots.push(t.to_string());
        }
        self.output.staging_roots = roots;
        if self.output.archive.is_empty() {
            self.output.archive = "./media/archive".into();
        }
        if self.output.container.is_empty() {
            self.output.container = "mp4".into();
        }
        if self.output.min_archive_mb < 0 {
            self.output.min_archive_mb = 0;
        }
        // 合并模式二选一：非法值收敛为 parts；parts 模式下片数<=0 视为 1（至少每片一组）。
        if self.output.archive_merge_parts_per_group < 0 {
            self.output.archive_merge_parts_per_group = 0;
        }
        self.output.archive_merge_mode = match self.output.archive_merge_mode.trim() {
            "duration" => "duration".into(),
            _ => "parts".into(),
        };
        if self.output.archive_merge_mode == "parts"
            && self.output.archive_merge_parts_per_group <= 0
        {
            self.output.archive_merge_parts_per_group = 1;
        }
        if self.output.archive_merge_max_duration_sec < 0 {
            self.output.archive_merge_max_duration_sec = 0;
        }
        if self.output.archive_merge_max_size_mb < 0 {
            self.output.archive_merge_max_size_mb = 0;
        }
        if self.output.archive_merge_gap_sec < 0 {
            self.output.archive_merge_gap_sec = 5;
        }
        // 缺片守卫：非法值收敛为 warn（默认档），比例夹到 [0,1]；非有限值也给默认。
        let guard = self
            .output
            .archive_merge_missing_guard
            .trim()
            .to_ascii_lowercase();
        self.output.archive_merge_missing_guard = match guard.as_str() {
            "off" => "off".into(),
            "block" => "block".into(),
            _ => "warn".into(),
        };
        let ratio = self.output.archive_merge_missing_max_ratio;
        self.output.archive_merge_missing_max_ratio = if ratio.is_finite() {
            ratio.clamp(0.0, 1.0)
        } else {
            0.05
        };
        // 时间轴口径：空串归一为默认 `preserved`（`docs/03` §4.0）。大小写/空白容忍，
        // 非法值不在这里悄悄改写——留给 `validate` 明确报错，避免「写成 compressed
        // 少个字母就被当成默认值」静默改变成品时间轴语义。
        let timeline = self
            .output
            .archive_merge_timeline
            .trim()
            .to_ascii_lowercase();
        self.output.archive_merge_timeline = if timeline.is_empty() {
            "preserved".into()
        } else {
            timeline
        };
    }

    fn tiering_normalize(&mut self) {
        let t = &mut self.tiering;
        // `hot_days` 与 `min_free_gb` 负数没有意义：抬到 0（= 不启用），
        // 而不是报错——用户写 `-1` 多半是想「关掉」。
        if t.hot_days < 0 {
            t.hot_days = 0;
        }
        if t.min_free_gb < 0 {
            t.min_free_gb = 0;
        }
        // 冷区根与热区同路径 = 自己搬给自己：`place` 会算出 `dest == src`，
        // 某些平台 `rename` 同路径直接成功、某些报错，行为不确定。整段关掉。
        let cold = t.cold_root.trim().to_string();
        if !cold.is_empty() && same_path(&cold, &self.output.archive) {
            t.cold_root = String::new();
            t.hot_days = 0;
        }
    }

    fn recorder_normalize(&mut self) {
        let r = &mut self.recorder;
        if r.interval <= 0 {
            r.interval = 20;
        }
        if r.max_concurrent <= 0 {
            r.max_concurrent = 4;
        }
        if r.ffmpeg_path.is_empty() {
            r.ffmpeg_path = "ffmpeg".into();
        }
        if r.ffprobe_path.is_empty() {
            r.ffprobe_path = "ffprobe".into();
        }
        if r.stall_timeout <= 0 {
            r.stall_timeout = 45;
        }
        if r.min_file_size_mb <= 0 {
            r.min_file_size_mb = 1;
        }
        if r.stall_err_divisor <= 0 {
            r.stall_err_divisor = 3;
        }
        if r.segment_concurrency <= 0 {
            r.segment_concurrency = 4;
        }
        // 档位等待：负数为非法值 → 回落默认 15s；`0` 是「关闭等待」的显式语义，保留。
        if r.quality_wait_secs < 0 {
            r.quality_wait_secs = 15;
        }
        if r.quality_wait_poll_secs <= 0 {
            r.quality_wait_poll_secs = 1;
        }
        if r.file_template.is_empty() {
            r.file_template = "{platform}/{host}/{date}/{host}_{date}_{time}.mp4".into();
        }
        if r.staging_template.is_empty() {
            r.staging_template = "{platform}/{host}/{date}/{host}_{date}_{time}".into();
        }
        // FLV 直链参数夹取（对齐 girlscam 的合法区间）：0/越界一律夹回合法带。
        // buf_size_kb ∈ [32, 256]；reconnect_delay_max ∈ [1, 30] 秒。0 表示
        // 「沿用 ffmpeg 内置默认」，故 0 时不强制改写，仅越界值夹取。
        if r.flv.buf_size_kb != 0 {
            r.flv.buf_size_kb = r.flv.buf_size_kb.clamp(32, 256);
        }
        if r.flv.reconnect_delay_max != 0 {
            r.flv.reconnect_delay_max = r.flv.reconnect_delay_max.clamp(1, 30);
        }
    }

    fn net_normalize(&mut self) {
        if self.net.browser_profile.is_empty() {
            self.net.browser_profile = "chrome".into();
        }
        if self.net.limits.per_host_rps <= 0 {
            self.net.limits.per_host_rps = 8;
        }
        if self.net.limits.global_concurrency <= 0 {
            self.net.limits.global_concurrency = 64;
        }
    }

    fn record_normalize(&mut self) {
        let r = &mut self.record;
        if r.poll_interval_ms <= 0 {
            r.poll_interval_ms = 1200;
        }
        if r.empty_round_limit <= 0 {
            r.empty_round_limit = 10;
        }
        if r.pending_limit <= 0 {
            r.pending_limit = 20;
        }
        if r.segment_fail_limit <= 0 {
            r.segment_fail_limit = 5;
        }
        if r.segment_timeout_sec <= 0 {
            r.segment_timeout_sec = 300;
        }
        if r.write_queue <= 0 {
            r.write_queue = 256;
        }
    }

    fn post_normalize(&mut self) {
        if self.post.workers <= 0 {
            self.post.workers = 2;
        }
        if self.post.queue_size <= 0 {
            self.post.queue_size = 64;
        }
        // 自适应并发的 CPU 阈值：夹到合法区间，并保证迟滞带非空
        // （cpu_low 必须严格小于 cpu_high，否则「加并发」永远先于「降并发」失效）。
        self.post.cpu_high_pct = self.post.cpu_high_pct.clamp(1.0, 100.0);
        self.post.cpu_low_pct = self.post.cpu_low_pct.clamp(0.0, 99.0);
        if self.post.cpu_low_pct >= self.post.cpu_high_pct {
            self.post.cpu_low_pct = (self.post.cpu_high_pct - 5.0).max(0.0);
        }
    }

    /// 转推段归一（`16-L7接入层` §12.2）。
    ///
    /// `bind` 的「空 = 随机端口」是合法语义（`effective_bind()` 会兜成
    /// `127.0.0.1:0`），所以这里只做去空白，不填空、不改语义。
    /// 去空白是必要的：`" 127.0.0.1:0 "` 原样进 `validate_relay` 会因为解析失败
    /// 被拒，而用户看不出问题是首尾空格。`token` 同样去首尾空白。
    fn relay_normalize(&mut self) {
        self.relay.bind = self.relay.bind.trim().to_string();
        self.relay.token = self.relay.token.trim().to_string();
        // 对外根地址允许用户带尾斜杠粘贴，归一成不带斜杠的纯源地址。
        self.relay.public_url = self
            .relay
            .public_url
            .trim()
            .trim_end_matches('/')
            .to_string();
    }

    /// 可观测性段归一（`21-可观测性与Grafana` §6）。
    ///
    /// `metrics_path` 空串兜成 `/metrics`：空路径不是「关闭指标」（关闭看
    /// `observe.prometheus`），而是「没填」，直接进 `validate_observe` 报
    /// `不得为空` 属于把「没填」当「填错」，用户还得自己去猜正确值。
    fn observe_normalize(&mut self) {
        if self.observe.metrics_path.trim().is_empty() {
            self.observe.metrics_path = "/metrics".into();
        }
        if self.observe.room_label_len == 0 {
            self.observe.room_label_len = 8;
        }
    }

    fn monitor_normalize(&mut self) {
        let m = &mut self.monitor;
        if m.disk_check_interval <= 0 {
            m.disk_check_interval = 60;
        }
        if m.heartbeat_timeout <= 0 {
            m.heartbeat_timeout = 10;
        }
        if m.event_history <= 0 {
            m.event_history = 500;
        }
    }

    fn alert_normalize(&mut self) {
        if self.alert.min_interval <= 0 {
            self.alert.min_interval = 300;
        }
    }

    /// `update.tools_dir` 空则回 `tools`（与 `scripts/fetch-ffmpeg.sh` 的
    /// `TOOLS_DIR` 默认值同口径）；镜像前缀去掉尾随 `/`，否则拼出来的
    /// `https://mirror//BtbN/...` 在部分网关会被当成路径穿越拒掉。
    fn update_normalize(&mut self) {
        if self.update.tools_dir.trim().is_empty() {
            self.update.tools_dir = "tools".into();
        }
        let m = self.update.ffmpeg_mirror.trim();
        if m.is_empty() {
            self.update.ffmpeg_mirror = String::new();
        } else {
            self.update.ffmpeg_mirror = m.trim_end_matches('/').to_string();
        }
        self.update.manifest_url = self.update.manifest_url.trim().to_string();
    }

    fn agora_normalize(&mut self) {
        if self.agora.uid.is_empty() {
            self.agora.uid = "0".into();
        }
    }
}

/// `recorder.flv.reconnect_delay_max = 0` 时的内置退避上限（秒）。
pub const DEFAULT_RECONNECT_DELAY_MAX_SEC: u64 = 5;
/// 退避上限收敛区间（秒），见 11-媒体面 §6.3。
const RECONNECT_DELAY_MAX_RANGE: (u64, u64) = (1, 30);

/// 配置值 → 重连退避上限（毫秒）。`0`/负数取 5s，收敛到 1–30s。
///
/// 放在 `config` 而非某个驱动里：FLV 与 BIGO 原生 TS 两条链共用同一口径，
/// 各写一份迟早漂移。
#[must_use]
pub fn effective_reconnect_delay_max_ms(cfg: i64) -> u64 {
    let sec = if cfg > 0 {
        cfg as u64
    } else {
        DEFAULT_RECONNECT_DELAY_MAX_SEC
    };
    let (lo, hi) = RECONNECT_DELAY_MAX_RANGE;
    sec.clamp(lo, hi).saturating_mul(1000)
}

/// 两个路径是否指向同一位置（只做字面比较 + 去尾斜杠，不做 canonicalize）。
///
/// 冷热分层用它判断「冷区根是不是就是热区」——这个场景下两个值都来自
/// 配置文件，用户写的是同一串字符，字面比较足够；canonicalize 还要求路径
/// 已存在，而冷区根首次配置时往往还不存在。
pub fn same_path(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().trim_end_matches(['/', '\\']).to_string();
    !a.trim().is_empty() && norm(a) == norm(b)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn staging_roots_trimmed_and_deduped_in_order() {
        let mut c = Config::default();
        c.output.staging_roots = vec![
            "  /mnt/a  ".into(),
            "".into(),
            "/mnt/a".into(),
            "/mnt/b".into(),
            "   ".into(),
        ];
        c.normalize();
        assert_eq!(
            c.output.staging_roots,
            vec!["/mnt/a".to_string(), "/mnt/b".to_string()]
        );
    }

    #[test]
    fn flv_buf_and_reconnect_clamped() {
        // 越界夹取。
        let mut c = Config::default();
        c.recorder.flv.buf_size_kb = 1000;
        c.recorder.flv.reconnect_delay_max = 999;
        c.normalize();
        assert_eq!(c.recorder.flv.buf_size_kb, 256);
        assert_eq!(c.recorder.flv.reconnect_delay_max, 30);

        // 过小夹回下界。
        let mut c = Config::default();
        c.recorder.flv.buf_size_kb = 8;
        c.recorder.flv.reconnect_delay_max = -3;
        c.normalize();
        assert_eq!(c.recorder.flv.buf_size_kb, 32);
        assert_eq!(c.recorder.flv.reconnect_delay_max, 1);

        // 0 表示沿用内置默认，不强制改写。
        let mut c = Config::default();
        c.recorder.flv.buf_size_kb = 0;
        c.recorder.flv.reconnect_delay_max = 0;
        c.normalize();
        assert_eq!(c.recorder.flv.buf_size_kb, 0);
        assert_eq!(c.recorder.flv.reconnect_delay_max, 0);
    }

    #[test]
    fn post_cpu_band_clamped_and_ordered() {
        // 越界夹取。
        let mut c = Config::default();
        c.post.cpu_high_pct = 200.0;
        c.post.cpu_low_pct = -5.0;
        c.normalize();
        assert_eq!(c.post.cpu_high_pct, 100.0);
        assert_eq!(c.post.cpu_low_pct, 0.0);
        // 迟滞带为空（low>=high）→ low 回落到 high-5。
        let mut c = Config::default();
        c.post.cpu_high_pct = 60.0;
        c.post.cpu_low_pct = 60.0;
        c.normalize();
        assert_eq!(c.post.cpu_high_pct, 60.0);
        assert_eq!(c.post.cpu_low_pct, 55.0);
    }

    #[test]
    fn zero_and_empty_get_defaults() {
        // 用 Default::default() 造一个「全 0 / 全空」的配置（很多字段 0），
        // normalize 后关键字段必须回到合理默认。
        let mut c = Config::default();
        c.rpc.bind.clear();
        c.recorder.interval = 0;
        c.recorder.max_concurrent = 0;
        c.recorder.stall_err_divisor = 0;
        c.recorder.segment_concurrency = 0;
        c.recorder.quality_wait_secs = -5;
        c.recorder.quality_wait_poll_secs = 0;
        c.recorder.file_template.clear();
        c.post.workers = 0;
        c.monitor.heartbeat_timeout = 0;
        c.alert.min_interval = 0;
        c.agora.uid.clear();
        c.output.archive_merge_gap_sec = -1;
        c.net.limits.per_host_rps = 0;
        c.record.poll_interval_ms = 0;

        c.normalize();

        assert_eq!(c.rpc.bind, ":18080");
        assert_eq!(c.recorder.interval, 20);
        assert_eq!(c.recorder.max_concurrent, 4);
        assert_eq!(c.recorder.stall_err_divisor, 3);
        assert_eq!(c.recorder.segment_concurrency, 4);
        assert_eq!(c.recorder.quality_wait_secs, 15, "负数回落默认窗口");
        assert_eq!(c.recorder.quality_wait_poll_secs, 1, "0 走默认 1s");
        assert!(!c.recorder.file_template.is_empty());
        assert_eq!(c.post.workers, 2);
        assert_eq!(c.monitor.heartbeat_timeout, 10);
        assert_eq!(c.alert.min_interval, 300);
        assert_eq!(c.agora.uid, "0");
        assert_eq!(c.output.archive_merge_gap_sec, 5);
        assert_eq!(c.net.limits.per_host_rps, 8);
        assert_eq!(c.record.poll_interval_ms, 1200);
    }

    /// 档位等待的 `0` 是**显式关闭**语义：normalize 不能把它改回默认窗口，
    /// 否则用户写了 `quality_wait_secs: 0` 却仍被拖 15s 才开录。
    #[test]
    fn quality_wait_zero_stays_off() {
        let mut c = Config::default();
        c.recorder.quality_wait_secs = 0;
        c.recorder.quality_wait_poll_secs = 0;
        c.normalize();
        assert_eq!(c.recorder.quality_wait_secs, 0);
        assert_eq!(c.recorder.quality_wait_poll_secs, 1);
    }

    /// 缺片守卫归一：非法策略收敛为 `warn`，比例夹到 `[0,1]`，非有限值给默认。
    ///
    /// 策略写成 `Block` / ` BLOCK ` 这类大小写/空白差异一律按 `block` 处理——
    /// 用户手写配置时这两种最常出现，静默降级成 `warn` 会让「阻断」失效。
    #[test]
    fn missing_guard_is_normalized() {
        let mut c = Config::default();
        c.output.archive_merge_missing_guard = " BLOCK ".into();
        c.output.archive_merge_missing_max_ratio = 1.7;
        c.normalize();
        assert_eq!(c.output.archive_merge_missing_guard, "block");
        assert_eq!(c.output.archive_merge_missing_max_ratio, 1.0);

        let mut c = Config::default();
        c.output.archive_merge_missing_guard = "off".into();
        c.output.archive_merge_missing_max_ratio = -0.2;
        c.normalize();
        assert_eq!(c.output.archive_merge_missing_guard, "off");
        assert_eq!(c.output.archive_merge_missing_max_ratio, 0.0);

        let mut c = Config::default();
        c.output.archive_merge_missing_guard = "bogus".into();
        c.output.archive_merge_missing_max_ratio = f64::NAN;
        c.normalize();
        assert_eq!(c.output.archive_merge_missing_guard, "warn");
        assert_eq!(c.output.archive_merge_missing_max_ratio, 0.05);
    }

    /// 时间轴口径归一：去空白 + 小写，空串回默认 `preserved`；非法值不在归一里
    /// 悄悄改写（交给 `validate` 报错，避免写错一个字母就静默换掉成品时间轴语义）。
    #[test]
    fn archive_merge_timeline_is_normalized() {
        let mut c = Config::default();
        c.output.archive_merge_timeline = "  ".into();
        c.normalize();
        assert_eq!(c.output.archive_merge_timeline, "preserved", "空串回默认");

        let mut c = Config::default();
        c.output.archive_merge_timeline = " Compressed ".into();
        c.normalize();
        assert_eq!(c.output.archive_merge_timeline, "compressed");

        let mut c = Config::default();
        c.output.archive_merge_timeline = "compressd".into();
        c.normalize();
        assert_eq!(
            c.output.archive_merge_timeline, "compressd",
            "非法值原样保留，由 validate 显式报错"
        );
    }

    /// `relay` 段归一：只去首尾空白，不改「空 = 随机端口」的语义。
    ///
    /// 空白必须去——`" 127.0.0.1:0 "` 原样进 `validate_relay` 会因为
    /// `SocketAddr` 解析失败被拒，而用户看不出问题是首尾空格。
    #[test]
    fn relay_bind_is_trimmed_but_blank_stays_blank() {
        let mut c = Config::default();
        c.relay.bind = "  127.0.0.1:9000  ".into();
        c.normalize();
        assert_eq!(c.relay.bind, "127.0.0.1:9000");

        let mut c = Config::default();
        c.relay.bind = "   ".into();
        c.normalize();
        assert_eq!(
            c.relay.bind, "",
            "空仍是空，由 effective_bind() 兜 127.0.0.1:0"
        );
        assert_eq!(c.relay.effective_bind(), "127.0.0.1:0");
    }

    /// `observe` 段归一：空路径兜成 `/metrics`、标签长度 0 兜成 8。
    ///
    /// 空路径不是「关闭指标」（关闭看 `observe.prometheus`），而是「没填」。
    /// 直接进 `validate_observe` 会报「不得为空」，等于把「没填」当「填错」。
    #[test]
    fn observe_blank_gets_defaults() {
        let mut c = Config::default();
        c.observe.metrics_path = "  ".into();
        c.observe.room_label_len = 0;
        c.normalize();
        assert_eq!(c.observe.metrics_path, "/metrics");
        assert_eq!(c.observe.room_label_len, 8);
    }

    /// 合法值不动（`metrics_path` 自定义路径、`room_label_len` 自定义长度）。
    #[test]
    fn observe_legal_values_untouched() {
        let mut c = Config::default();
        c.observe.metrics_path = "/metrics/export".into();
        c.observe.room_label_len = 16;
        c.normalize();
        assert_eq!(c.observe.metrics_path, "/metrics/export");
        assert_eq!(c.observe.room_label_len, 16);
    }

    #[test]
    fn archive_merge_mode_normalizes_per_girlscam() {
        let mut c = Config::default();
        // 非法 mode 收敛为 parts；parts 模式片数 <=0 抬到 1。
        c.output.archive_merge_mode = "bogus".into();
        c.output.archive_merge_parts_per_group = 0;
        c.normalize();
        assert_eq!(c.output.archive_merge_mode, "parts");
        assert_eq!(c.output.archive_merge_parts_per_group, 1);

        // 合法 duration 原样保留，parts_per_group 不强制抬。
        c.output.archive_merge_mode = "duration".into();
        c.output.archive_merge_parts_per_group = -3;
        c.normalize();
        assert_eq!(c.output.archive_merge_mode, "duration");
        assert_eq!(c.output.archive_merge_parts_per_group, 0);
    }

    #[test]
    fn legal_values_untouched() {
        let mut c = Config::default();
        c.recorder.interval = 35;
        c.recorder.max_concurrent = 8;
        c.normalize();
        assert_eq!(c.recorder.interval, 35);
        assert_eq!(c.recorder.max_concurrent, 8);
    }
}
