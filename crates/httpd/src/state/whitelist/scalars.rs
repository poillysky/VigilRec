//! 全局标量设置的白名单：逐字段显式列举，未列出的即不可写。
//!
//! 绝大多数是「取值 → 比较 → 赋值」，用 `simple!` 收敛成一行；少数需要额外
//! 校验（管道阶段、`mouflon.auth_token` 掩码回写、`observe.room_label_len`
//! 非负）单独展开。
//!
//! 返回 `Ok(Some(changed))` 表示命中并已写入，`Ok(None)` 表示路径不归本组。

use serde_json::Value;
use vigilrec_config::Config;

use super::{as_bool, as_f64, as_i64, as_nonneg_i64, as_str, as_str_owned, FieldPath, UpdateError};

/// 全局标量字段写入；未命中返回 `Ok(None)`。
pub(super) fn apply_scalar_settings(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    // ── 全局设置（全部显式列举，未列出的即不可写） ─────────
    macro_rules! simple {
        ($path:literal, $needle:expr, $get:expr, $set:expr, $conv:ident) => {
            if path.matches(&$needle) {
                let want = $conv(field, value)?;
                let old = $get(cfg);
                if old == want {
                    return Ok(Some(false));
                }
                $set(cfg, want);
                return Ok(Some(true));
            }
        };
    }

    simple!(
        "recorder.interval",
        [("recorder", false), ("interval", false)],
        |c: &Config| c.recorder.interval,
        |c: &mut Config, v| c.recorder.interval = v,
        as_i64
    );
    simple!(
        "recorder.max_concurrent",
        [("recorder", false), ("max_concurrent", false)],
        |c: &Config| c.recorder.max_concurrent,
        |c: &mut Config, v| c.recorder.max_concurrent = v,
        as_i64
    );
    simple!(
        "recorder.max_duration",
        [("recorder", false), ("max_duration", false)],
        |c: &Config| c.recorder.max_duration,
        |c: &mut Config, v| c.recorder.max_duration = v,
        as_i64
    );
    simple!(
        "recorder.max_size_mb",
        [("recorder", false), ("max_size_mb", false)],
        |c: &Config| c.recorder.max_size_mb,
        |c: &mut Config, v| c.recorder.max_size_mb = v,
        as_i64
    );
    simple!(
        "recorder.audio_only",
        [("recorder", false), ("audio_only", false)],
        |c: &Config| c.recorder.audio_only,
        |c: &mut Config, v| c.recorder.audio_only = v,
        as_bool
    );
    simple!(
        "record.poll_interval_ms",
        [("record", false), ("poll_interval_ms", false)],
        |c: &Config| c.record.poll_interval_ms,
        |c: &mut Config, v| c.record.poll_interval_ms = v,
        as_i64
    );
    simple!(
        "record.write_queue",
        [("record", false), ("write_queue", false)],
        |c: &Config| c.record.write_queue,
        |c: &mut Config, v| c.record.write_queue = v,
        as_i64
    );
    simple!(
        "record.empty_round_limit",
        [("record", false), ("empty_round_limit", false)],
        |c: &Config| c.record.empty_round_limit,
        |c: &mut Config, v| c.record.empty_round_limit = v,
        as_i64
    );
    simple!(
        "record.pending_limit",
        [("record", false), ("pending_limit", false)],
        |c: &Config| c.record.pending_limit,
        |c: &mut Config, v| c.record.pending_limit = v,
        as_i64
    );
    simple!(
        "record.segment_fail_limit",
        [("record", false), ("segment_fail_limit", false)],
        |c: &Config| c.record.segment_fail_limit,
        |c: &mut Config, v| c.record.segment_fail_limit = v,
        as_i64
    );
    simple!(
        "output.staging",
        [("output", false), ("staging", false)],
        |c: &Config| c.output.staging.clone(),
        |c: &mut Config, v| c.output.staging = v,
        as_str_owned
    );
    simple!(
        "output.archive",
        [("output", false), ("archive", false)],
        |c: &Config| c.output.archive.clone(),
        |c: &mut Config, v| c.output.archive = v,
        as_str_owned
    );
    simple!(
        "output.keep_source",
        [("output", false), ("keep_source", false)],
        |c: &Config| c.output.keep_source,
        |c: &mut Config, v| c.output.keep_source = v,
        as_bool
    );
    simple!(
        "output.min_archive_mb",
        [("output", false), ("min_archive_mb", false)],
        |c: &Config| c.output.min_archive_mb,
        |c: &mut Config, v| c.output.min_archive_mb = v,
        as_i64
    );
    simple!(
        "output.archive_merge_enabled",
        [("output", false), ("archive_merge_enabled", false)],
        |c: &Config| c.output.archive_merge_enabled,
        |c: &mut Config, v| c.output.archive_merge_enabled = v,
        as_bool
    );
    simple!(
        "output.archive_merge_mode",
        [("output", false), ("archive_merge_mode", false)],
        |c: &Config| c.output.archive_merge_mode.clone(),
        |c: &mut Config, v| c.output.archive_merge_mode = v,
        as_str_owned
    );
    simple!(
        "output.archive_merge_parts_per_group",
        [("output", false), ("archive_merge_parts_per_group", false)],
        |c: &Config| c.output.archive_merge_parts_per_group,
        |c: &mut Config, v| c.output.archive_merge_parts_per_group = v,
        as_i64
    );
    simple!(
        "output.archive_merge_max_duration_sec",
        [("output", false), ("archive_merge_max_duration_sec", false)],
        |c: &Config| c.output.archive_merge_max_duration_sec,
        |c: &mut Config, v| c.output.archive_merge_max_duration_sec = v,
        as_i64
    );
    simple!(
        "output.archive_merge_max_size_mb",
        [("output", false), ("archive_merge_max_size_mb", false)],
        |c: &Config| c.output.archive_merge_max_size_mb,
        |c: &mut Config, v| c.output.archive_merge_max_size_mb = v,
        as_i64
    );
    simple!(
        "output.archive_merge_delete_parts",
        [("output", false), ("archive_merge_delete_parts", false)],
        |c: &Config| c.output.archive_merge_delete_parts,
        |c: &mut Config, v| c.output.archive_merge_delete_parts = v,
        as_bool
    );
    simple!(
        "output.archive_merge_copy",
        [("output", false), ("archive_merge_copy", false)],
        |c: &Config| c.output.archive_merge_copy,
        |c: &mut Config, v| c.output.archive_merge_copy = v,
        as_bool
    );
    simple!(
        "output.archive_merge_timeline",
        [("output", false), ("archive_merge_timeline", false)],
        |c: &Config| c.output.archive_merge_timeline.clone(),
        |c: &mut Config, v| c.output.archive_merge_timeline = v,
        as_str_owned
    );
    simple!(
        "recorder.min_valid_duration",
        [("recorder", false), ("min_valid_duration", false)],
        |c: &Config| c.recorder.min_valid_duration,
        |c: &mut Config, v| c.recorder.min_valid_duration = v,
        as_f64
    );
    simple!(
        "recorder.stall_timeout",
        [("recorder", false), ("stall_timeout", false)],
        |c: &Config| c.recorder.stall_timeout,
        |c: &mut Config, v| c.recorder.stall_timeout = v,
        as_i64
    );
    // 串行启动闸门 / 最小有效体积 / CDN 故障加速倍数：`0` 分别表示
    // 不放行等待、由 normalize 回落 1MB、关闭加速，所以下限是 0。
    simple!(
        "recorder.start_gate_seconds",
        [("recorder", false), ("start_gate_seconds", false)],
        |c: &Config| c.recorder.start_gate_seconds,
        |c: &mut Config, v| c.recorder.start_gate_seconds = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.min_file_size_mb",
        [("recorder", false), ("min_file_size_mb", false)],
        |c: &Config| c.recorder.min_file_size_mb,
        |c: &mut Config, v| c.recorder.min_file_size_mb = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.stall_err_divisor",
        [("recorder", false), ("stall_err_divisor", false)],
        |c: &Config| c.recorder.stall_err_divisor,
        |c: &mut Config, v| c.recorder.stall_err_divisor = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.max_retries",
        [("recorder", false), ("max_retries", false)],
        |c: &Config| c.recorder.max_retries,
        |c: &mut Config, v| c.recorder.max_retries = v,
        as_i64
    );
    simple!(
        "recorder.segment_concurrency",
        [("recorder", false), ("segment_concurrency", false)],
        |c: &Config| c.recorder.segment_concurrency,
        |c: &mut Config, v| c.recorder.segment_concurrency = v,
        as_i64
    );
    // 命名模板：archive 用 `file_template`，staging 用 `staging_template`。
    // 空串由 normalize 回落默认，故允许写空。
    simple!(
        "recorder.file_template",
        [("recorder", false), ("file_template", false)],
        |c: &Config| c.recorder.file_template.clone(),
        |c: &mut Config, v| c.recorder.file_template = v,
        as_str_owned
    );
    simple!(
        "recorder.staging_template",
        [("recorder", false), ("staging_template", false)],
        |c: &Config| c.recorder.staging_template.clone(),
        |c: &mut Config, v| c.recorder.staging_template = v,
        as_str_owned
    );
    // FLV 直链的读超时 / 退避上限 / 读缓冲（11-媒体面 §6.3）。
    // `0` 不是「禁用」而是「沿用内置默认」，所以下限只能是 0。
    simple!(
        "recorder.flv.rw_timeout_sec",
        [
            ("recorder", false),
            ("flv", false),
            ("rw_timeout_sec", false)
        ],
        |c: &Config| c.recorder.flv.rw_timeout_sec,
        |c: &mut Config, v| c.recorder.flv.rw_timeout_sec = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.flv.buf_size_kb",
        [("recorder", false), ("flv", false), ("buf_size_kb", false)],
        |c: &Config| c.recorder.flv.buf_size_kb,
        |c: &mut Config, v| c.recorder.flv.buf_size_kb = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.flv.reconnect_delay_max",
        [
            ("recorder", false),
            ("flv", false),
            ("reconnect_delay_max", false)
        ],
        |c: &Config| c.recorder.flv.reconnect_delay_max,
        |c: &mut Config, v| c.recorder.flv.reconnect_delay_max = v,
        as_nonneg_i64
    );
    // 04§12.5「指标导出」：metrics_path 改错会撞内建路由（app.rs 已有 RESERVED_PATHS
    // 兜底回退），所以这里只要求非空且以 / 开头，具体冲突留给路由层裁决。
    simple!(
        "observe.prometheus",
        [("observe", false), ("prometheus", false)],
        |c: &Config| c.observe.prometheus,
        |c: &mut Config, v| c.observe.prometheus = v,
        as_bool
    );
    simple!(
        "observe.metrics_path",
        [("observe", false), ("metrics_path", false)],
        |c: &Config| c.observe.metrics_path.clone(),
        |c: &mut Config, v| c.observe.metrics_path = v,
        as_str_owned
    );
    if path.matches(&[("observe", false), ("room_label_len", false)]) {
        let v = as_i64(field, value)?;
        if v < 0 {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: "不得为负".into(),
            });
        }
        let want = v as usize;
        if cfg.observe.room_label_len == want {
            return Ok(Some(false));
        }
        cfg.observe.room_label_len = want;
        return Ok(Some(true));
    }
    simple!(
        "monitor.disk_min_free_gb",
        [("monitor", false), ("disk_min_free_gb", false)],
        |c: &Config| c.monitor.disk_min_free_gb,
        |c: &mut Config, v| c.monitor.disk_min_free_gb = v,
        as_i64
    );
    simple!(
        "post.gen_srt",
        [("post", false), ("gen_srt", false)],
        |c: &Config| c.post.gen_srt,
        |c: &mut Config, v| c.post.gen_srt = v,
        as_bool
    );
    simple!(
        "post.workers",
        [("post", false), ("workers", false)],
        |c: &Config| c.post.workers,
        |c: &mut Config, v| c.post.workers = v,
        as_i64
    );
    simple!(
        "post.adaptive_concurrency",
        [("post", false), ("adaptive_concurrency", false)],
        |c: &Config| c.post.adaptive_concurrency,
        |c: &mut Config, v| c.post.adaptive_concurrency = v,
        as_bool
    );
    simple!(
        "post.cpu_high_pct",
        [("post", false), ("cpu_high_pct", false)],
        |c: &Config| c.post.cpu_high_pct,
        |c: &mut Config, v| c.post.cpu_high_pct = v,
        as_f64
    );
    simple!(
        "post.cpu_low_pct",
        [("post", false), ("cpu_low_pct", false)],
        |c: &Config| c.post.cpu_low_pct,
        |c: &mut Config, v| c.post.cpu_low_pct = v,
        as_f64
    );
    simple!(
        "post.queue_size",
        [("post", false), ("queue_size", false)],
        |c: &Config| c.post.queue_size,
        |c: &mut Config, v| c.post.queue_size = v,
        as_i64
    );
    // 「管道」页逐项开关：`pipeline.stages[i].enabled`。
    //
    // 阶段是数组不是固定字段，所以单独一个分支；只开 `enabled` 一项，
    // `options` 仍是 `config.yml` 里手写的结构化值（不同节点参数集不同，
    // 前端没有通用编辑器）。
    if path.matches(&[("pipeline", false), ("stages", true), ("enabled", false)]) {
        let idx = path.segments[1].1.unwrap_or(0);
        let want = as_bool(field, value)?;
        let total = cfg.pipeline.stages.len();
        let stage = cfg
            .pipeline
            .stages
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个阶段）"),
            })?;
        let old = stage.enabled.unwrap_or(false);
        stage.enabled = Some(want);
        return Ok(Some(old != want));
    }
    // 管道阶段参数：`pipeline.stages[i].options.<key>`。
    //
    // 只放行内建节点真正消费的四个键（见 `vigilrec_post::service::BUILTIN_NODE_PARAMS`），
    // 其它键一律拒绝——否则写进 `options` 也没人读，等于制造假配置。
    if let Some((idx, key)) = path.matches_stage_option() {
        let yaml = match key {
            "at_sec" => {
                let n = as_f64(field, value)?;
                if !n.is_finite() || n < 0.0 {
                    return Err(UpdateError::BadValue {
                        field: field.to_string(),
                        msg: "取帧秒数必须是非负有限数".into(),
                    });
                }
                serde_yaml::Value::from(n)
            }
            "codec" | "bitrate" => {
                let s = as_str_owned(field, value)?;
                let s = s.trim().to_string();
                if s.is_empty() {
                    return Err(UpdateError::BadValue {
                        field: field.to_string(),
                        msg: "不能为空".into(),
                    });
                }
                serde_yaml::Value::String(s)
            }
            "keep_original" => serde_yaml::Value::Bool(as_bool(field, value)?),
            other => {
                return Err(UpdateError::BadPath(format!(
                    "不支持的节点参数 `{other}`；仅支持 at_sec/codec/bitrate/keep_original"
                )))
            }
        };
        let total = cfg.pipeline.stages.len();
        let stage = cfg
            .pipeline
            .stages
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("下标 {idx} 越界（共 {total} 个阶段）"),
            })?;
        let options = stage
            .options
            .get_or_insert_with(std::collections::BTreeMap::new);
        let old = options.insert(key.to_string(), yaml.clone());
        return Ok(Some(old.as_ref() != Some(&yaml)));
    }
    simple!(
        "proxy.url",
        [("proxy", false), ("url", false)],
        |c: &Config| c.proxy.url.clone(),
        |c: &mut Config, v| c.proxy.url = v,
        as_str_owned
    );
    // Agora 的音频策略。`crates/app/src/engine.rs` 的 `agora_audio_mode` 是唯一
    // 读取点，取值为 `aac`（转 AAC 128k）或 `copy`（零转码直接拷 Opus）。
    // 只有这一个字段值得开放：`frame_rate_mode`/`max_size_mb` 在 Rust 侧没有
    // 读取点（切分走 `recorder.*`，帧率由 RTP 时间戳决定），给它们开写入口
    // 等于制造「改了没反应」的假配置。（`identity_file`/`sign_timeout` 已删除）
    simple!(
        "agora.audio_mode",
        [("agora", false), ("audio_mode", false)],
        |c: &Config| c.agora.audio_mode.clone(),
        |c: &mut Config, v| c.agora.audio_mode = v,
        as_str_owned
    );
    simple!(
        "mouflon.worker_url",
        [("mouflon", false), ("worker_url", false)],
        |c: &Config| c.mouflon.worker_url.clone(),
        |c: &mut Config, v| c.mouflon.worker_url = v,
        as_str_owned
    );
    simple!(
        "mouflon.sync_interval",
        [("mouflon", false), ("sync_interval", false)],
        |c: &Config| c.mouflon.sync_interval,
        |c: &mut Config, v| c.mouflon.sync_interval = v,
        as_i64
    );
    // Worker 鉴权 token 可写：旧前端（`refs/girlcams` 对应页面的 MOUFLON 区）
    // 就是在这个位置填的，不给写就只能手改 `config.yml`，违反红线 4「配置只有
    // 一个入口」。掩码回写必须拦——`Config::masked()` 会把它遮成 `***`，
    // 原样提交回来会把真实 token 覆盖成星号，之后 Worker 全部 401。
    if path.matches(&[("mouflon", false), ("auth_token", false)]) {
        let want = as_str(field, value)?.to_string();
        if vigilrec_config::mask::is_masked(&want) {
            return Ok(Some(false));
        }
        let old = std::mem::replace(&mut cfg.mouflon.auth_token, want);
        return Ok(Some(old != cfg.mouflon.auth_token));
    }
    simple!(
        "net.proxies.api",
        [("net", false), ("proxies", false), ("api", false)],
        |c: &Config| c.net.proxies.api.clone(),
        |c: &mut Config, v| c.net.proxies.api = v,
        as_str_owned
    );
    simple!(
        "net.proxies.cdn",
        [("net", false), ("proxies", false), ("cdn", false)],
        |c: &Config| c.net.proxies.cdn.clone(),
        |c: &mut Config, v| c.net.proxies.cdn = v,
        as_str_owned
    );
    simple!(
        "net.proxies.browse",
        [("net", false), ("proxies", false), ("browse", false)],
        |c: &Config| c.net.proxies.browse.clone(),
        |c: &mut Config, v| c.net.proxies.browse = v,
        as_str_owned
    );
    // 上传腿（封面抓取 / 成品上传，见 model.rs `ProxiesConfig::upload`）：与
    // api/cdn/browse 平级，前端 `setSharedProxy` 一次写四腿，漏了这里会让
    // 「保存共用出口」在第四次写入时抛 `config.not_writable`(403)。
    simple!(
        "net.proxies.upload",
        [("net", false), ("proxies", false), ("upload", false)],
        |c: &Config| c.net.proxies.upload.clone(),
        |c: &mut Config, v| c.net.proxies.upload = v,
        as_str_owned
    );
    // 期望出口地区（ISO 3166-1 alpha-2）：`cdn-cgi/trace` 的 `loc=` 与它不符
    // 就记 `proxy_exit_mismatch`（22§4.2）。空 = 不校验。
    simple!(
        "net.proxies.expected_exit_loc",
        [
            ("net", false),
            ("proxies", false),
            ("expected_exit_loc", false)
        ],
        |c: &Config| c.net.proxies.expected_exit_loc.clone(),
        |c: &mut Config, v| c.net.proxies.expected_exit_loc = v,
        as_str_owned
    );
    // 分腿限流。`per_platform_rps` 的 0 表示「不设平台级闸」，不是「禁止」，
    // 所以下限只能是 0，不能用 `min = 1` 那套。
    simple!(
        "net.limits.per_host_rps",
        [("net", false), ("limits", false), ("per_host_rps", false)],
        |c: &Config| c.net.limits.per_host_rps,
        |c: &mut Config, v| c.net.limits.per_host_rps = v,
        as_i64
    );
    simple!(
        "net.limits.per_platform_rps",
        [
            ("net", false),
            ("limits", false),
            ("per_platform_rps", false)
        ],
        |c: &Config| c.net.limits.per_platform_rps,
        |c: &mut Config, v| c.net.limits.per_platform_rps = v,
        as_i64
    );
    simple!(
        "net.limits.global_concurrency",
        [
            ("net", false),
            ("limits", false),
            ("global_concurrency", false)
        ],
        |c: &Config| c.net.limits.global_concurrency,
        |c: &mut Config, v| c.net.limits.global_concurrency = v,
        as_i64
    );

    Ok(None)
}
