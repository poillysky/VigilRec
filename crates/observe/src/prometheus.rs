//! Prometheus text 渲染（`21§2.1` 指标清单的编码实现）。
//!
//! # 为什么手写而不用 `prometheus` crate
//!
//! 官方 crate 的价值在于「注册表 + Collector trait」，而我们的指标是**抓取时
//! 现算**的（`21§2.3`），没有长期存活的注册表；引入它反而要为了 17 条指标维护
//! 一堆 `Arc<Gauge>` 的生命周期，并额外拖 `protobuf` 相关依赖。text format 本身
//! 是十来行的事，且**完全可单测**（对拍字符串比对比二进制协议更直接）。
//!
//! # 格式要点
//!
//! - 每个指标名首次出现前必须有一对 `# HELP` / `# TYPE`，重复定义整批抓取失败。
//! - label 值里 `\`、`"`、换行必须转义（[`escape_label`]）。
//! - counter 必须以 `_total` 结尾（Prometheus 的 `rate()` 靠这个约定推导）。
//! - gauge 值可以是任意浮点；**不能是 NaN/Inf**，否则整批抓取被拒。

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::room_state::RoomState;
use crate::snapshot::Snapshot;

/// 房间状态编码表（供 Grafana 面板与告警规则引用，避免各处写死数字）。
pub const STATE_CODE: [(RoomState, u8); 8] = [
    (RoomState::Idle, 0),
    (RoomState::Probing, 1),
    (RoomState::Resolving, 2),
    (RoomState::Starting, 3),
    (RoomState::Recording, 4),
    (RoomState::Finalizing, 5),
    (RoomState::Backoff, 6),
    (RoomState::Paused, 7),
];

/// 转义 label 值（Prometheus text format 只要求转义这三个）。
///
/// 换行必须转成 `\n` 字面量：房间 id 里出现换行（用户复制粘贴带进来的）会让
/// 该行被截断，后续所有行错位，抓取直接报 `unexpected end of input`。
pub fn escape_label(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// 把房间 id 截成 `room` 标签（按字符边界，不切坏中文）。
///
/// 截断后若与已用标签重名，追加 `-2`、`-3`… 去重。**必须去重**：两个房间的
/// 前 8 位相同（`alice-2024` 与 `alice-2025`）时，Prometheus 会因为重复的
/// label 组合而拒绝整个指标族，表现为「加了个房间，监控全黑」。
pub fn room_label(room_id: &str, len: usize, used: &mut BTreeSet<String>) -> String {
    let len = len.max(1);
    let base: String = room_id.chars().take(len).collect();
    let base = if base.is_empty() {
        "unknown".to_string()
    } else {
        base
    };
    if used.insert(base.clone()) {
        return base;
    }
    for n in 2..=u32::MAX {
        let cand = format!("{base}-{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    base
}

/// 写一行 `# HELP` + `# TYPE` + 值（无 label 的 gauge/counter）。
fn metric(s: &mut String, name: &str, kind: &str, help: &str, value: impl std::fmt::Display) {
    let _ = writeln!(s, "# HELP {name} {help}");
    let _ = writeln!(s, "# TYPE {name} {kind}");
    let _ = writeln!(s, "{name} {value}");
}

/// 写一行带 label 的样本（不写 HELP/TYPE，由调用方先写一次）。
fn sample(s: &mut String, name: &str, labels: &[(&str, String)], value: impl std::fmt::Display) {
    if labels.is_empty() {
        let _ = writeln!(s, "{name} {value}");
        return;
    }
    let _ = write!(s, "{name}{{");
    for (i, (k, v)) in labels.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(s, "{k}=\"{}\"", escape_label(v));
    }
    let _ = writeln!(s, "}} {value}");
}

/// 浮点值规整：NaN/Inf 一律落 0（整批抓取失败的代价远大于一个失真的点）。
fn num(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// 渲染整份 Prometheus text。
pub fn render(sn: &Snapshot) -> String {
    let mut s = String::with_capacity(4096);

    // ── 进程级 ──────────────────────────────────────────────
    metric(
        &mut s,
        "vigilrec_up",
        "gauge",
        "进程存活（恒 1，靠抓取判断）",
        1,
    );

    let _ = writeln!(s, "# HELP vigilrec_build_info 版本信息（恒 1）");
    let _ = writeln!(s, "# TYPE vigilrec_build_info gauge");
    sample(
        &mut s,
        "vigilrec_build_info",
        &[
            ("version", sn.version.clone()),
            ("api_version", sn.api_version.clone()),
        ],
        1,
    );

    metric(
        &mut s,
        "vigilrec_uptime_seconds",
        "counter",
        "进程运行时长（秒）",
        sn.uptime_secs,
    );

    metric(
        &mut s,
        "vigilrec_probe_queue_depth",
        "gauge",
        "探测队列当前深度（持续增长说明预算/上游吞吐不足）",
        sn.probe_queue_depth,
    );

    // ── 房间维度 ────────────────────────────────────────────
    let mut used = BTreeSet::new();
    let labels: Vec<(String, String)> = sn
        .rooms
        .iter()
        .map(|r| {
            (
                room_label(&r.room_id, sn.room_label_len, &mut used),
                r.platform.clone(),
            )
        })
        .collect();

    if !sn.rooms.is_empty() {
        let _ = writeln!(
            s,
            "# HELP vigilrec_room_state 房间状态编码（0=idle..7=paused，见 21§2.2）"
        );
        let _ = writeln!(s, "# TYPE vigilrec_room_state gauge");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_room_state",
                &[("room", label.clone()), ("platform", platform.clone())],
                r.state.code(),
            );
        }

        let _ = writeln!(s, "# HELP vigilrec_room_live 是否开播（1/0）");
        let _ = writeln!(s, "# TYPE vigilrec_room_live gauge");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_room_live",
                &[("room", label.clone()), ("platform", platform.clone())],
                u8::from(r.live),
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_rooms_total 各状态房间数（聚合）");
    let _ = writeln!(s, "# TYPE vigilrec_rooms_total gauge");
    for (state, n) in sn.rooms_by_state() {
        sample(
            &mut s,
            "vigilrec_rooms_total",
            &[("state", state.as_str().to_string())],
            n,
        );
    }

    metric(
        &mut s,
        "vigilrec_rooms_recording",
        "gauge",
        "正在录制房间数",
        sn.rooms_recording(),
    );

    // ── 录制吞吐 ────────────────────────────────────────────
    if !sn.rooms.is_empty() {
        let _ = writeln!(s, "# HELP vigilrec_recorder_bytes_total 累计写入字节");
        let _ = writeln!(s, "# TYPE vigilrec_recorder_bytes_total counter");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_recorder_bytes_total",
                &[
                    ("room", label.clone()),
                    ("platform", platform.clone()),
                    ("protocol", r.protocol.clone()),
                ],
                r.bytes,
            );
        }

        let _ = writeln!(
            s,
            "# HELP vigilrec_recorder_duration_seconds 累计录制时长（秒）"
        );
        let _ = writeln!(s, "# TYPE vigilrec_recorder_duration_seconds counter");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_recorder_duration_seconds",
                &[("room", label.clone()), ("platform", platform.clone())],
                num(r.duration_secs),
            );
        }

        let _ = writeln!(s, "# HELP vigilrec_recorder_segments_total 累计分片数");
        let _ = writeln!(s, "# TYPE vigilrec_recorder_segments_total counter");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_recorder_segments_total",
                &[("room", label.clone()), ("platform", platform.clone())],
                r.segments,
            );
        }

        let _ = writeln!(
            s,
            "# HELP vigilrec_recorder_gaps_total 累计缺口分片（>0 且增长=产物有空洞）"
        );
        let _ = writeln!(s, "# TYPE vigilrec_recorder_gaps_total counter");
        for (r, (label, platform)) in sn.rooms.iter().zip(labels.iter()) {
            sample(
                &mut s,
                "vigilrec_recorder_gaps_total",
                &[("room", label.clone()), ("platform", platform.clone())],
                r.gaps,
            );
        }
    }

    // ── 会话 / 网络 / 兜底 / 错误 ────────────────────────────
    let _ = writeln!(s, "# HELP vigilrec_session_active 活跃会话数");
    let _ = writeln!(s, "# TYPE vigilrec_session_active gauge");
    if sn.sessions_by_protocol.is_empty() {
        sample(&mut s, "vigilrec_session_active", &[], 0);
    } else {
        for (protocol, n) in &sn.sessions_by_protocol {
            sample(
                &mut s,
                "vigilrec_session_active",
                &[("protocol", protocol.clone())],
                n,
            );
        }
    }

    let _ = writeln!(
        s,
        "# HELP vigilrec_ffmpeg_fallback_total ffmpeg 兜底次数（零转码下应 ≈0）"
    );
    let _ = writeln!(s, "# TYPE vigilrec_ffmpeg_fallback_total counter");
    if sn.fallbacks.is_empty() {
        sample(
            &mut s,
            "vigilrec_ffmpeg_fallback_total",
            &[("reason", "none".into())],
            0,
        );
    } else {
        for f in &sn.fallbacks {
            sample(
                &mut s,
                "vigilrec_ffmpeg_fallback_total",
                &[("reason", f.reason.clone())],
                f.count,
            );
        }
    }

    let _ = writeln!(
        s,
        "# HELP vigilrec_network_retry_total 重试次数（按错误类）"
    );
    let _ = writeln!(s, "# TYPE vigilrec_network_retry_total counter");
    if sn.retries.is_empty() {
        sample(
            &mut s,
            "vigilrec_network_retry_total",
            &[("kind", "none".into())],
            0,
        );
    } else {
        for r in &sn.retries {
            sample(
                &mut s,
                "vigilrec_network_retry_total",
                &[("kind", r.kind.clone())],
                r.count,
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_disk_free_bytes 各盘可用字节");
    let _ = writeln!(s, "# TYPE vigilrec_disk_free_bytes gauge");
    if sn.disks.is_empty() {
        sample(
            &mut s,
            "vigilrec_disk_free_bytes",
            &[("path", "none".into())],
            0,
        );
    } else {
        for d in &sn.disks {
            sample(
                &mut s,
                "vigilrec_disk_free_bytes",
                &[("path", d.path.clone())],
                d.free,
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_disk_used_ratio 各盘使用率 0..1");
    let _ = writeln!(s, "# TYPE vigilrec_disk_used_ratio gauge");
    if sn.disks.is_empty() {
        sample(
            &mut s,
            "vigilrec_disk_used_ratio",
            &[("path", "none".into())],
            0,
        );
    } else {
        for d in &sn.disks {
            sample(
                &mut s,
                "vigilrec_disk_used_ratio",
                &[("path", d.path.clone())],
                num(d.used_ratio()),
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_errors_total 按错误码累计");
    let _ = writeln!(s, "# TYPE vigilrec_errors_total counter");
    if sn.errors.is_empty() {
        sample(
            &mut s,
            "vigilrec_errors_total",
            &[("room", "none".into()), ("code", "none".into())],
            0,
        );
    } else {
        let mut err_used = BTreeSet::new();
        for e in &sn.errors {
            let label = room_label(&e.room_id, sn.room_label_len, &mut err_used);
            sample(
                &mut s,
                "vigilrec_errors_total",
                &[("room", label), ("code", e.code.clone())],
                e.count,
            );
        }
    }

    let _ = writeln!(
        s,
        "# HELP vigilrec_layer_errors_total 按架构层/错误码累计的失败数（故障定位到层）"
    );
    let _ = writeln!(s, "# TYPE vigilrec_layer_errors_total counter");
    if sn.layer_errors.is_empty() {
        sample(
            &mut s,
            "vigilrec_layer_errors_total",
            &[
                ("layer", "none".into()),
                ("code", "none".into()),
                ("retryable", "false".into()),
            ],
            0,
        );
    } else {
        for e in &sn.layer_errors {
            sample(
                &mut s,
                "vigilrec_layer_errors_total",
                &[
                    ("layer", e.layer.clone()),
                    ("code", e.code.clone()),
                    (
                        "retryable",
                        if e.retryable { "true" } else { "false" }.into(),
                    ),
                ],
                e.count,
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_notify_sent_total 通知发送次数");
    let _ = writeln!(s, "# TYPE vigilrec_notify_sent_total counter");
    if sn.notify.is_empty() {
        sample(
            &mut s,
            "vigilrec_notify_sent_total",
            &[("channel", "none".into()), ("ok", "true".into())],
            0,
        );
    } else {
        for n in &sn.notify {
            sample(
                &mut s,
                "vigilrec_notify_sent_total",
                &[("channel", n.channel.clone()), ("ok", "true".into())],
                n.ok,
            );
            sample(
                &mut s,
                "vigilrec_notify_sent_total",
                &[("channel", n.channel.clone()), ("ok", "false".into())],
                n.failed,
            );
        }
    }

    let _ = writeln!(s, "# HELP vigilrec_post_completed_total 后处理成功数");
    let _ = writeln!(s, "# TYPE vigilrec_post_completed_total counter");
    sample(
        &mut s,
        "vigilrec_post_completed_total",
        &[],
        sn.post_completed,
    );
    let _ = writeln!(s, "# HELP vigilrec_post_failed_total 后处理失败数");
    let _ = writeln!(s, "# TYPE vigilrec_post_failed_total counter");
    sample(&mut s, "vigilrec_post_failed_total", &[], sn.post_failed);

    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::snapshot::{DiskSample, ErrorCount, LayerErrorCount, NotifyCount, RoomSample};

    fn full() -> Snapshot {
        let mut s = Snapshot::new("0.1.0", "1.0").with_uptime(120);
        s.push_room(
            RoomSample::new("alice", "stripchat", RoomState::Recording, true)
                .with_counters(2048, 60.0, 30, 2)
                .with_protocol("hls"),
        );
        s.push_room(RoomSample::new("bob", "baoyu", RoomState::Idle, false));
        s.push_disk(DiskSample::new("staging", "/data/staging", 1000, 100).with_low(true));
        s.sessions_by_protocol = vec![("hls".into(), 1)];
        s.retries = vec![crate::snapshot::RetryCount {
            kind: "timeout".into(),
            count: 3,
        }];
        s.fallbacks = vec![crate::snapshot::FallbackCount {
            reason: "ts_parse".into(),
            count: 1,
        }];
        s.errors = vec![ErrorCount {
            room_id: "alice".into(),
            code: "NET_TIMEOUT".into(),
            count: 4,
        }];
        s.layer_errors = vec![LayerErrorCount {
            layer: "l2_protocol".into(),
            code: "NET_TIMEOUT".into(),
            retryable: true,
            count: 3,
        }];
        s.notify = vec![NotifyCount {
            channel: "telegram#chat".into(),
            ok: 5,
            failed: 1,
        }];
        s.post_completed = 7;
        s.post_failed = 2;
        s
    }

    #[test]
    fn renders_all_documented_metrics() {
        let t = render(&full());
        for name in [
            "vigilrec_up",
            "vigilrec_build_info",
            "vigilrec_room_state",
            "vigilrec_room_live",
            "vigilrec_rooms_total",
            "vigilrec_rooms_recording",
            "vigilrec_recorder_bytes_total",
            "vigilrec_recorder_duration_seconds",
            "vigilrec_recorder_segments_total",
            "vigilrec_recorder_gaps_total",
            "vigilrec_session_active",
            "vigilrec_ffmpeg_fallback_total",
            "vigilrec_network_retry_total",
            "vigilrec_disk_free_bytes",
            "vigilrec_disk_used_ratio",
            "vigilrec_errors_total",
            "vigilrec_layer_errors_total",
            "vigilrec_notify_sent_total",
            "vigilrec_uptime_seconds",
            "vigilrec_probe_queue_depth",
        ] {
            assert!(t.contains(&format!("# TYPE {name} ")), "缺 {name}\n{t}");
        }
    }

    /// 每个指标名只能定义一次 TYPE，否则整批抓取失败。
    #[test]
    fn each_metric_has_exactly_one_type_line() {
        let t = render(&full());
        let mut names: Vec<&str> = t
            .lines()
            .filter_map(|l| l.strip_prefix("# TYPE "))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "存在重复的 TYPE 定义");
    }

    #[test]
    fn up_is_always_one() {
        let t = render(&Snapshot::new("v", "a"));
        assert!(t.contains("vigilrec_up 1"));
    }

    #[test]
    fn room_state_uses_numeric_codes() {
        let t = render(&full());
        assert!(t.contains("vigilrec_room_state{room=\"alice\",platform=\"stripchat\"} 4"));
        assert!(t.contains("vigilrec_room_state{room=\"bob\",platform=\"baoyu\"} 0"));
    }

    #[test]
    fn rooms_total_keeps_all_eight_states() {
        let t = render(&full());
        let n = t
            .lines()
            .filter(|l| l.starts_with("vigilrec_rooms_total{"))
            .count();
        assert_eq!(n, 8, "{t}");
        assert!(t.contains("vigilrec_rooms_total{state=\"paused\"} 0"));
    }

    #[test]
    fn empty_snapshot_still_valid_text() {
        let t = render(&Snapshot::new("v", "a"));
        // 没有任何房间时，带 label 的指标仍要给一个 0 值样本，否则
        // Grafana 里该指标整条缺失，图上是「无数据」而不是 0。
        assert!(t.contains("vigilrec_disk_free_bytes{path=\"none\"} 0"));
        assert!(t.contains("vigilrec_ffmpeg_fallback_total{reason=\"none\"} 0"));
        assert!(t.contains("vigilrec_session_active 0"));
        assert!(t.contains("vigilrec_rooms_recording 0"));
        // 无房间时不该出现 room 维度的 TYPE 头。
        assert!(!t.contains("# TYPE vigilrec_room_state"));
    }

    #[test]
    fn label_escaping_covers_backslash_quote_newline() {
        assert_eq!(escape_label("a\\b"), "a\\\\b");
        assert_eq!(escape_label("a\"b"), "a\\\"b");
        assert_eq!(escape_label("a\nb"), "a\\nb");
        assert_eq!(escape_label("a\rb"), "a\\rb");
        assert_eq!(escape_label("正常中文"), "正常中文");
    }

    /// 房间 id 里带换行不能把整份输出搞乱。
    #[test]
    fn newline_in_room_id_does_not_break_output() {
        let mut s = Snapshot::new("v", "a");
        s.push_room(RoomSample::new("a\nb", "x", RoomState::Idle, false));
        let t = render(&s);
        assert!(t.contains("room=\"a\\nb\""));
        // 每个非注释行都必须是 `name{...} value` 或 `name value`。
        for line in t.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            assert_eq!(
                line.matches(' ').count(),
                1,
                "行内空格数异常（值里混入了空格）: {line}"
            );
        }
    }

    #[test]
    fn duplicate_room_prefixes_get_distinct_labels() {
        let mut used = BTreeSet::new();
        let a = room_label("alice-2024", 8, &mut used);
        let b = room_label("alice-2025", 8, &mut used);
        let c = room_label("alice-2026", 8, &mut used);
        assert_eq!(a, "alice-20");
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_eq!(b, "alice-20-2");
        assert_eq!(c, "alice-20-3");
    }

    #[test]
    fn room_label_respects_char_boundaries() {
        let mut used = BTreeSet::new();
        // 8 个字符的中文 id 不按字节切（按字节切会产出半个字符）。
        let l = room_label("一二三四五六七八九十", 4, &mut used);
        assert_eq!(l, "一二三四");
        assert_eq!(l.chars().count(), 4);
    }

    #[test]
    fn empty_room_id_falls_back_to_unknown() {
        let mut used = BTreeSet::new();
        assert_eq!(room_label("", 8, &mut used), "unknown");
    }

    #[test]
    fn state_code_table_matches_room_state() {
        for (state, code) in STATE_CODE {
            assert_eq!(state.code(), code);
        }
        assert_eq!(STATE_CODE.len(), 8);
    }

    /// 值里出现 NaN 时不能原样写出（Prometheus 会拒收 `NaN` 以外的形态）。
    #[test]
    fn non_finite_values_are_zeroed() {
        let mut s = Snapshot::new("v", "a");
        s.push_room(
            RoomSample::new("r", "p", RoomState::Recording, true).with_counters(0, f64::NAN, 0, 0),
        );
        let t = render(&s);
        assert!(t.contains("vigilrec_recorder_duration_seconds{room=\"r\",platform=\"p\"} 0"));
        assert!(!t.contains("NaN"));
    }

    #[test]
    fn notify_renders_both_outcomes() {
        let t = render(&full());
        assert!(t.contains("vigilrec_notify_sent_total{channel=\"telegram#chat\",ok=\"true\"} 5"));
        assert!(t.contains("vigilrec_notify_sent_total{channel=\"telegram#chat\",ok=\"false\"} 1"));
    }

    #[test]
    fn layer_errors_carry_layer_code_and_retryable_labels() {
        let t = render(&full());
        assert!(t.contains(
            "vigilrec_layer_errors_total{layer=\"l2_protocol\",code=\"NET_TIMEOUT\",retryable=\"true\"} 3"
        ));
    }

    #[test]
    fn empty_layer_errors_render_zero_sample() {
        let t = render(&Snapshot::new("v", "a"));
        assert!(t.contains(
            "vigilrec_layer_errors_total{layer=\"none\",code=\"none\",retryable=\"false\"} 0"
        ));
    }

    #[test]
    fn gaps_and_bytes_carry_protocol_label() {
        let t = render(&full());
        assert!(t.contains(
            "vigilrec_recorder_bytes_total{room=\"alice\",platform=\"stripchat\",protocol=\"hls\"} 2048"
        ));
        assert!(t.contains("vigilrec_recorder_gaps_total{room=\"alice\",platform=\"stripchat\"} 2"));
    }
}
