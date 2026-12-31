//! `state` 的快照投影 / 白名单 / 编辑器单测。
//!
//! 拆分自原单文件 `state.rs` 的 `mod tests`，内容与断言原样保留：这些用例是
//! 「白名单边界」与「乐观锁 + 落盘顺序」的唯一回归网。

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use serde_json::json;
use vigilrec_config::store::ConfigStore;
use vigilrec_config::{Config, RoomConfig};

use crate::events::EventBus;

use super::*;

fn cfg_with_rooms() -> Config {
    let mut platforms = std::collections::BTreeMap::new();
    platforms.insert(
        "baoyu".to_string(),
        vigilrec_config::PlatformConfig {
            enabled: true,
            ..Default::default()
        },
    );
    Config {
        rooms: vec![
            RoomConfig {
                platform: "twitch".into(),
                url: "https://twitch.tv/a".into(),
                name: "a".into(),
                ..Default::default()
            },
            RoomConfig {
                platform: "twitch".into(),
                url: "https://twitch.tv/b".into(),
                name: "b".into(),
                important: true,
                ..Default::default()
            },
        ],
        platforms_cfg: platforms,
        ..Default::default()
    }
}

fn store() -> (Arc<ConfigStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yml");
    let store = Arc::new(ConfigStore::from_config(path, cfg_with_rooms()));
    (store, dir)
}

#[test]
fn path_parsing_accepts_documented_shapes() {
    let p = FieldPath::parse("recorder.interval").unwrap();
    assert_eq!(p.render(), "recorder.interval");
    let p = FieldPath::parse("rooms[2].enabled").unwrap();
    assert_eq!(p.segments[0].1, Some(2));
    assert_eq!(p.render(), "rooms[2].enabled");
    let p = FieldPath::parse("platforms_cfg.baoyu.enabled").unwrap();
    assert_eq!(p.matches_platform("enabled").as_deref(), Some("baoyu"));
    assert_eq!(p.matches_platform("use_proxy"), None);
    assert_eq!(p.render(), "platforms_cfg.baoyu.enabled");
}

/// 分腿认证路径必须能被 `matches_proxy_auth` 认出来，且只认四腿两槽。
///
/// 这条容易写错的地方是段数：`net.proxy_auth.api.password` 是四段，而
/// `matches` 系列方法都按段数精确匹配，多一个 `.extra` 就会静默落到
/// 「未知字段」，前端只看到「字段不可写」而不知道为什么。
#[test]
fn proxy_auth_paths_resolve_to_leg_and_slot() {
    let p = FieldPath::parse("net.proxy_auth.api.password").unwrap();
    assert_eq!(
        p.matches_proxy_auth(),
        Some(("api".to_string(), "password".to_string()))
    );
    let p = FieldPath::parse("net.proxy_auth.browse.username").unwrap();
    assert_eq!(
        p.matches_proxy_auth(),
        Some(("browse".to_string(), "username".to_string()))
    );
    for bad in [
        "net.proxy_auth.direct.password",   // 腿名不在四腿内
        "net.proxy_auth.api.token",         // 槽名不对
        "net.proxy_auth.api",               // 段数不足
        "net.proxy_auth.api.password.deep", // 段数过多
        "net.proxies.api",                  // 完全不同的路径
    ] {
        let p = FieldPath::parse(bad).unwrap();
        assert_eq!(p.matches_proxy_auth(), None, "{bad} 不该被认成认证路径");
    }
}

/// 代理 URL 的 `***@host` 掩码回写：保留旧 userinfo，只应用新 host/path；旧值
/// 无 userinfo 时保持旧值，不把字面 `***` 写成密码。
#[test]
fn proxy_url_masked_writeback_preserves_userinfo() {
    let mut cfg = cfg_with_rooms();
    cfg.net.proxies.api = "http://u:p@proxy:8080".into();
    let p = FieldPath::parse("net.proxies.api").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!("http://***@proxy2:9090")).unwrap());
    assert_eq!(cfg.net.proxies.api, "http://u:p@proxy2:9090");
    // 平台级代理腿同样还原（含 upload 腿可写）。
    cfg.profiles.insert(
        "stripchat".into(),
        vigilrec_config::ProfileConfig::default(),
    );
    let pp = FieldPath::parse("profiles.stripchat.platform_proxies.stripchat.upload").unwrap();
    apply_update(&mut cfg, &pp, &json!("socks5://a:b@px:1080")).unwrap();
    assert!(
        apply_update(&mut cfg, &pp, &json!("socks5://***@px2:1080")).unwrap(),
        "host 变更应落盘且保留旧凭据"
    );
    let group = cfg.profiles["stripchat"]
        .platform_proxies
        .get("stripchat")
        .unwrap();
    assert_eq!(group.upload, "socks5://a:b@px2:1080");
    // 旧值无 userinfo：掩码回写保持旧值，不写入 `***`。
    cfg.net.proxies.cdn = "http://proxy:8080".into();
    let p2 = FieldPath::parse("net.proxies.cdn").unwrap();
    assert!(!apply_update(&mut cfg, &p2, &json!("http://***@proxy:8080")).unwrap());
    assert_eq!(cfg.net.proxies.cdn, "http://proxy:8080");
}

/// 分腿认证的掩码回写必须是 no-op。
///
/// `/api/config` 把已存密码吐成 `***`，用户没动它就点保存时前端会原样
/// 回传。若不拦，真实密码会被三个星号覆盖——这个 bug 在凭据类字段上
/// 反复出现过（`mouflon.auth_token` 同款），所以单独钉一条。
#[test]
fn proxy_auth_masked_writeback_is_noop() {
    let mut cfg = cfg_with_rooms();
    cfg.net.proxy_auth.cdn.password = "real-secret".into();
    let p = FieldPath::parse("net.proxy_auth.cdn.password").unwrap();
    let changed = apply_update(&mut cfg, &p, &json!("***")).unwrap();
    assert!(!changed, "掩码回写不该被当成改动");
    assert_eq!(cfg.net.proxy_auth.cdn.password, "real-secret");
    // 真值仍然可以正常写入
    let changed = apply_update(&mut cfg, &p, &json!("new-secret")).unwrap();
    assert!(changed);
    assert_eq!(cfg.net.proxy_auth.cdn.password, "new-secret");
}

/// 兜底策略是枚举：`direct` / `fail` 之外必须报错，且错误要带字段名。
///
/// 不带 `field` 的话前端只能弹「配置非法」，用户在一屏 40 个字段里
/// 找不到是哪一项。
#[test]
fn proxy_fallback_rejects_unknown_value() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("net.proxy_fallback").unwrap();
    let err = apply_update(&mut cfg, &p, &json!("retry")).unwrap_err();
    match err {
        UpdateError::BadValue { field, msg } => {
            assert_eq!(field, "net.proxy_fallback");
            assert!(msg.contains("direct"), "错误信息要说明合法值：{msg}");
        }
        other => panic!("期望 BadValue，实际 {other:?}"),
    }
    let ok = apply_update(&mut cfg, &p, &json!("fail")).unwrap();
    assert!(ok);
    assert_eq!(cfg.net.proxy_fallback, "fail");
}

/// 备份代理列表里的空串必须被剔掉。
///
/// 前端「加一行」按钮会留下空行；如果空串进列表，`proxy/status` 的
/// `backups` 计数就会显示「2 条」而实际只有 1 条可用。
#[test]
fn proxy_backups_drops_blank_entries() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("net.proxy_backups").unwrap();
    apply_update(
        &mut cfg,
        &p,
        &json!(["socks5://127.0.0.1:1081", "", "  ", "http://10.0.0.2:8080"]),
    )
    .unwrap();
    assert_eq!(
        cfg.net.proxy_backups,
        vec!["socks5://127.0.0.1:1081", "http://10.0.0.2:8080"]
    );
}

/// 备份代理的掩码 userinfo 必须按旧值还原，不能把真实凭据覆写成 `***`。
#[test]
fn proxy_backups_restores_masked_userinfo() {
    let mut cfg = cfg_with_rooms();
    cfg.net.proxy_backups = vec![
        "socks5://alice:s3cret@127.0.0.1:1081".to_string(),
        "http://bob:pw@10.0.0.2:8080".to_string(),
    ];
    let p = FieldPath::parse("net.proxy_backups").unwrap();
    // 重排顺序后仍按 host 匹配还原正确凭据。
    apply_update(
        &mut cfg,
        &p,
        &json!(["http://***@10.0.0.2:8080", "socks5://***@127.0.0.1:1081"]),
    )
    .unwrap();
    assert_eq!(
        cfg.net.proxy_backups,
        vec![
            "http://bob:pw@10.0.0.2:8080",
            "socks5://alice:s3cret@127.0.0.1:1081"
        ]
    );
    // 模拟 GET 后的掩码回写 + 删掉第二行（只剩第一行，且主机没改）。
    apply_update(&mut cfg, &p, &json!(["socks5://***@127.0.0.1:1081"])).unwrap();
    assert_eq!(
        cfg.net.proxy_backups,
        vec!["socks5://alice:s3cret@127.0.0.1:1081"]
    );
}

#[test]
fn path_parsing_rejects_garbage() {
    for bad in ["", "a..b", "rooms[", "rooms[x]", "a.b.", "[0]", "a.b*"] {
        assert!(
            matches!(FieldPath::parse(bad), Err(UpdateError::BadPath(_))),
            "应拒绝 {bad:?}"
        );
    }
}

#[test]
fn room_field_updates() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("rooms[1].enabled").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(false)).unwrap());
    assert!(!cfg.rooms[1].is_enabled());
    // 再写同值 → 未改动
    assert!(!apply_update(&mut cfg, &p, &json!(false)).unwrap());
    let p = FieldPath::parse("rooms[0].important").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
    assert!(cfg.rooms[0].important);
}

#[test]
fn room_profile_empty_becomes_none() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("rooms[0].profile").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!("nsfw")).unwrap());
    assert_eq!(cfg.rooms[0].profile.as_deref(), Some("nsfw"));
    assert!(apply_update(&mut cfg, &p, &json!("")).unwrap());
    assert!(cfg.rooms[0].profile.is_none());
}

#[test]
fn room_index_out_of_range_is_reported() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("rooms[9].enabled").unwrap();
    let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    assert!(err.to_string().contains("越界"));
}

/// 出厂配置 `platforms_cfg` 是空表，第一次点开平台必须能写进去。
///
/// 早先这里直接 `get_mut`，于是「界面上列得出抖音，但一保存就报未知平台」——
/// 平台在能力矩阵里存在，只是配置里还没实例化。
#[test]
fn platform_entry_is_created_on_first_write() {
    let mut cfg = cfg_with_rooms();
    cfg.platforms_cfg.clear();
    let p = FieldPath::parse("platforms_cfg.douyin.enabled").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
    assert!(cfg.platforms_cfg["douyin"].enabled);
    // 矩阵声明过的 extra 字段同样能创建后写入。
    let p = FieldPath::parse("platforms_cfg.douyin.quality").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!("origin")).unwrap());
    assert_eq!(cfg.platforms_cfg["douyin"].extra["quality"], "origin");
    // 矩阵里没有的平台仍然拒绝，不能凭一次 PUT 塞任意 key。
    let p = FieldPath::parse("platforms_cfg.ghost.enabled").unwrap();
    let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
    assert!(err.to_string().contains("未知平台"));
}

#[test]
fn platform_field_updates() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("platforms_cfg.baoyu.enabled").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(false)).unwrap());
    assert!(!cfg.platforms_cfg["baoyu"].enabled);
    let p = FieldPath::parse("platforms_cfg.ghost.enabled").unwrap();
    let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
    assert!(err.to_string().contains("未知平台"));
}

#[test]
fn global_settings_update_and_validate() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("recorder.interval").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(45)).unwrap());
    assert_eq!(cfg.recorder.interval, 45);
    let p = FieldPath::parse("net.browser_profile").unwrap();
    let err = apply_update(&mut cfg, &p, &json!("netscape")).unwrap_err();
    assert!(err.to_string().contains("chrome"));
}

/// `mouflon.auth_token` 可写，但**掩码回写必须静默无操作**。
///
/// 这条守的是「改 Worker token 时不会把自己锁在门外」：`GET /api/config`
/// 走 `masked()`，前端拿到 `***`，原样提交回来若被当真值就会把 token
/// 覆盖成星号，之后每次同步都 401 且日志里只有「Worker 返回状态 401」。
#[test]
fn mouflon_auth_token_is_writable_but_masked_writeback_is_noop() {
    let mut cfg = cfg_with_rooms();
    cfg.mouflon.auth_token = "real-token".into();
    let p = FieldPath::parse("mouflon.auth_token").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!("new-token")).unwrap());
    assert_eq!(cfg.mouflon.auth_token, "new-token");
    // 同值不取版本号
    assert!(!apply_update(&mut cfg, &p, &json!("new-token")).unwrap());
    // 掩码回写被忽略，原值不动
    assert!(!apply_update(&mut cfg, &p, &json!("***")).unwrap());
    assert_eq!(cfg.mouflon.auth_token, "new-token");
}

#[test]
fn unknown_field_is_not_writable() {
    let mut cfg = cfg_with_rooms();
    // 平台凭据**可写**（前端 `PlatformConfigModal` 用同一套控件渲染，
    // 不许写就只能手改 config.yml，违反「配置只有一个入口」）；
    // 真正的只读凭据是服务端自用的 token——它们没有对应的前端控件，
    // 也不该被任何 UI 覆写。`extra` 仍未开白名单。
    for field in [
        "agora.token",
        "mtproto.api_hash",
        "platforms_cfg.baoyu.extra.preferred_resolution",
    ] {
        let p = FieldPath::parse(field).unwrap();
        let err = apply_update(&mut cfg, &p, &json!("leak")).unwrap_err();
        assert_eq!(err.code(), "config.not_writable", "{field} 必须被拒");
        assert_eq!(err.status(), 403);
    }
}

/// 聚合平台子平台代理覆盖：`{子平台号: bool}` 必须可写（前端「子平台代理」
/// 弹窗整体提交），键与值都要校验。
#[test]
fn sub_proxies_is_writable_and_validated() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("platforms_cfg.baoyu.sub_proxies").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!({ "383": true })).unwrap());
    assert_eq!(
        cfg.platforms_cfg["baoyu"].sub_proxies.get("383"),
        Some(&true)
    );
    // 同值不取版本号
    assert!(!apply_update(&mut cfg, &p, &json!({ "383": true })).unwrap());
    // 值必须是布尔
    assert!(apply_update(&mut cfg, &p, &json!({ "383": "yes" })).is_err());
    // 键必须是子平台编号（纯数字）
    let err = apply_update(&mut cfg, &p, &json!({ "not-a-plat": true })).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    // 非法提交不得改动原值
    assert_eq!(
        cfg.platforms_cfg["baoyu"].sub_proxies.get("383"),
        Some(&true)
    );
}

#[test]
fn wrong_value_type_is_reported() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("recorder.interval").unwrap();
    let err = apply_update(&mut cfg, &p, &json!("45")).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
}

/// HLS 判停三阈值可写（`record.empty_round_limit` / `pending_limit` / `segment_fail_limit`）。
#[test]
fn record_stop_thresholds_are_writable() {
    let mut cfg = cfg_with_rooms();
    for (field, want) in [
        ("record.empty_round_limit", 3_i64),
        ("record.pending_limit", 7),
        ("record.segment_fail_limit", 2),
    ] {
        let p = FieldPath::parse(field).unwrap();
        apply_update(&mut cfg, &p, &json!(want)).unwrap();
    }
    assert_eq!(cfg.record.empty_round_limit, 3);
    assert_eq!(cfg.record.pending_limit, 7);
    assert_eq!(cfg.record.segment_fail_limit, 2);
}

/// HLS 档位等待与单片超时可写（0 合法：quality_wait_secs=0 关闭等待）。
#[test]
fn hls_tuning_fields_are_writable_with_validation() {
    let mut cfg = cfg_with_rooms();
    for (field, want) in [
        ("recorder.quality_wait_secs", 0_i64),
        ("recorder.quality_wait_poll_secs", 2),
        ("record.segment_timeout_sec", 120),
    ] {
        let p = FieldPath::parse(field).unwrap();
        apply_update(&mut cfg, &p, &json!(want)).unwrap();
    }
    assert_eq!(cfg.recorder.quality_wait_secs, 0);
    assert_eq!(cfg.recorder.quality_wait_poll_secs, 2);
    assert_eq!(cfg.record.segment_timeout_sec, 120);
    for field in [
        "recorder.quality_wait_secs",
        "recorder.quality_wait_poll_secs",
        "record.segment_timeout_sec",
    ] {
        let p = FieldPath::parse(field).unwrap();
        let err = apply_update(&mut cfg, &p, &json!(-1)).unwrap_err();
        assert_eq!(err.code(), "config.bad_value", "{field}");
    }
}

/// 管道阶段可选参数可用 null 删除（回落节点默认，如 at_sec 自动中点）。
#[test]
fn pipeline_stage_option_can_clear_with_null() {
    let mut cfg = cfg_with_rooms();
    cfg.pipeline.stages.push(vigilrec_config::PipelineStage {
        name: "extract_cover".into(),
        enabled: Some(true),
        options: Some(std::collections::BTreeMap::from([(
            "at_sec".to_string(),
            serde_yaml::Value::from(5),
        )])),
    });
    let p = FieldPath::parse("pipeline.stages[0].options.at_sec").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(null)).unwrap());
    assert!(
        cfg.pipeline.stages[0]
            .options
            .as_ref()
            .is_some_and(|o| o.get("at_sec").is_none()),
        "null 应删除 options.at_sec"
    );
    // 再次删除返回未变更。
    assert!(!apply_update(&mut cfg, &p, &json!(null)).unwrap());
    // 写入同样生效。
    assert!(apply_update(&mut cfg, &p, &json!(3.5)).unwrap());
    assert_eq!(
        cfg.pipeline.stages[0]
            .options
            .as_ref()
            .unwrap()
            .get("at_sec"),
        Some(&serde_yaml::Value::from(3.5))
    );
}

/// FLV 三参数可写，且拒绝负值/非整数（0 = 沿用内置默认）。
#[test]
fn flv_tuning_fields_are_writable_with_validation() {
    let mut cfg = cfg_with_rooms();
    for (field, want) in [
        ("recorder.flv.rw_timeout_sec", 12_i64),
        ("recorder.flv.buf_size_kb", 96),
        ("recorder.flv.reconnect_delay_max", 8),
    ] {
        let p = FieldPath::parse(field).unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(want)).unwrap());
    }
    assert_eq!(cfg.recorder.flv.rw_timeout_sec, 12);
    assert_eq!(cfg.recorder.flv.buf_size_kb, 96);
    assert_eq!(cfg.recorder.flv.reconnect_delay_max, 8);
    // 0 合法：表示沿用内置默认。
    let p = FieldPath::parse("recorder.flv.rw_timeout_sec").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(0)).unwrap());
    // 负值拒绝。
    let err = apply_update(&mut cfg, &p, &json!(-1)).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    // 非整数拒绝。
    let err = apply_update(&mut cfg, &p, &json!("15")).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
}

/// 全局录制参数可写：启动闸门 / 最小有效体积 / CDN 加速倍数。
#[test]
fn recorder_global_tuning_fields_are_writable() {
    let mut cfg = cfg_with_rooms();
    for (field, want) in [
        ("recorder.start_gate_seconds", 5_i64),
        ("recorder.min_file_size_mb", 2),
        ("recorder.stall_err_divisor", 4),
    ] {
        let p = FieldPath::parse(field).unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(want)).unwrap());
    }
    assert_eq!(cfg.recorder.start_gate_seconds, 5);
    assert_eq!(cfg.recorder.min_file_size_mb, 2);
    assert_eq!(cfg.recorder.stall_err_divisor, 4);
    let p = FieldPath::parse("recorder.stall_err_divisor").unwrap();
    let err = apply_update(&mut cfg, &p, &json!(-1)).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
}

/// 告警整体替换：掩码按同下标沿用旧值，未知渠道类型拒绝。
#[test]
fn alert_config_replaces_and_preserves_masked_secrets() {
    let mut cfg = cfg_with_rooms();
    cfg.alert.webhook = "https://real/hook".into();
    cfg.alert.channels = vec![vigilrec_config::AlertChannel {
        kind: "telegram".into(),
        url: "https://api.telegram.org/botREAL".into(),
        extra: "chat=1".into(),
    }];
    let p = FieldPath::parse("alert").unwrap();
    let value = json!({
        "webhook": "***",
        "min_interval": 60,
        "notify_on": ["disk_low"],
        "channels": [{ "kind": "telegram", "url": "***", "extra": "***" }],
    });
    assert!(apply_update(&mut cfg, &p, &value).unwrap());
    assert_eq!(cfg.alert.webhook, "https://real/hook");
    assert_eq!(cfg.alert.min_interval, 60);
    assert_eq!(cfg.alert.notify_on, vec!["disk_low"]);
    assert_eq!(
        cfg.alert.channels[0].url,
        "https://api.telegram.org/botREAL"
    );
    assert_eq!(cfg.alert.channels[0].extra, "chat=1");

    let bad = json!({
        "webhook": "",
        "min_interval": 0,
        "notify_on": [],
        "channels": [{ "kind": "nope", "url": "x", "extra": "" }],
    });
    let err = apply_update(&mut cfg, &p, &bad).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
}

/// 「管道」页逐项开关：`pipeline.stages[i].enabled` 可写，越界报错。
#[test]
fn pipeline_stage_toggle_is_writable() {
    let mut cfg = cfg_with_rooms();
    cfg.pipeline.stages = vec![
        vigilrec_config::PipelineStage {
            name: "gen_srt".into(),
            enabled: Some(false),
            options: None,
        },
        vigilrec_config::PipelineStage {
            name: "emby_metadata".into(),
            enabled: Some(true),
            options: None,
        },
    ];
    let p = FieldPath::parse("pipeline.stages[0].enabled").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
    assert_eq!(cfg.pipeline.stages[0].enabled, Some(true));
    // 同值不取版本号
    assert!(!apply_update(&mut cfg, &p, &json!(true)).unwrap());
    let p = FieldPath::parse("pipeline.stages[9].enabled").unwrap();
    let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
}

/// 管道阶段参数：只允许内建节点消费的四个键，类型/越界都要拒绝。
#[test]
fn pipeline_stage_options_are_writable() {
    let mut cfg = cfg_with_rooms();
    cfg.pipeline.stages = vec![vigilrec_config::PipelineStage {
        name: "extract_cover".into(),
        enabled: Some(true),
        options: None,
    }];
    for (field, value) in [
        ("pipeline.stages[0].options.at_sec", json!(3.5)),
        ("pipeline.stages[0].options.codec", json!("libmp3lame")),
        ("pipeline.stages[0].options.bitrate", json!("192k")),
        ("pipeline.stages[0].options.keep_original", json!(true)),
    ] {
        let p = FieldPath::parse(field).unwrap();
        assert!(apply_update(&mut cfg, &p, &value).unwrap(), "{field}");
    }
    let opts = cfg.pipeline.stages[0].options.as_ref().unwrap();
    assert_eq!(opts.get("at_sec"), Some(&serde_yaml::Value::from(3.5)));
    assert_eq!(
        opts.get("codec"),
        Some(&serde_yaml::Value::String("libmp3lame".into()))
    );
    assert_eq!(
        opts.get("bitrate"),
        Some(&serde_yaml::Value::String("192k".into()))
    );
    assert_eq!(
        opts.get("keep_original"),
        Some(&serde_yaml::Value::Bool(true))
    );
    // 未知键、越界、负值、类型错误全部拒绝。
    let p = FieldPath::parse("pipeline.stages[0].options.unknown").unwrap();
    assert!(matches!(
        apply_update(&mut cfg, &p, &json!(1)),
        Err(UpdateError::BadPath(_))
    ));
    let p = FieldPath::parse("pipeline.stages[9].options.at_sec").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(1)).is_err());
    let p = FieldPath::parse("pipeline.stages[0].options.at_sec").unwrap();
    assert!(apply_update(&mut cfg, &p, &json!(-1)).is_err());
    assert!(apply_update(&mut cfg, &p, &json!("3.5")).is_err());
}

#[test]
fn rooms_wholesale_replace() {
    let mut cfg = cfg_with_rooms();
    let p = FieldPath::parse("rooms").unwrap();
    let value = json!([{ "platform": "twitch", "url": "https://twitch.tv/c", "name": "c" }]);
    assert!(apply_update(&mut cfg, &p, &value).unwrap());
    assert_eq!(cfg.rooms.len(), 1);
    assert_eq!(cfg.rooms[0].name, "c");
}

#[test]
fn editor_commits_and_persists() {
    let (store, dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let outcome = editor
        .update(&FieldUpdate {
            field: "recorder.interval".into(),
            value: json!(33),
            version: None,
        })
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.version, 1);
    assert_eq!(store.load_full().recorder.interval, 33);
    // 落盘可重新加载
    let text = std::fs::read_to_string(dir.path().join("config.yml")).unwrap();
    assert!(text.contains("interval: 33"), "落盘内容: {text}");
}

#[test]
fn editor_skips_write_when_value_unchanged() {
    let (store, _dir) = store();
    let editor = ConfigEditor::new(store);
    let before = editor.version();
    let outcome = editor
        .update(&FieldUpdate {
            field: "recorder.interval".into(),
            value: json!(20), // 默认值就是 20
            version: None,
        })
        .unwrap();
    assert!(!outcome.changed);
    assert_eq!(outcome.version, before, "未改动不取号");
}

#[test]
fn editor_rejects_stale_version() {
    let (store, _dir) = store();
    let editor = ConfigEditor::new(store);
    editor
        .update(&FieldUpdate {
            field: "recorder.interval".into(),
            value: json!(30),
            version: None,
        })
        .unwrap();
    let err = editor
        .update(&FieldUpdate {
            field: "recorder.interval".into(),
            value: json!(40),
            version: Some(0),
        })
        .unwrap_err();
    assert!(matches!(err, UpdateError::VersionConflict { .. }));
    assert_eq!(err.status(), 409);
}

#[test]
fn editor_rejects_value_that_fails_validation() {
    let (store, _dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let err = editor
        .update(&FieldUpdate {
            field: "output.staging".into(),
            value: json!("  "),
            version: None,
        })
        .unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    // 内存快照未被污染
    assert_ne!(store.load_full().output.staging.trim(), "");
}

#[test]
fn replace_from_disk_picks_up_manual_edit_without_writing_back() {
    let (store, dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let path = dir.path().join("config.yml");
    // 模拟用户手改：直接改文件，不经任何接口。
    let mut on_disk = (*store.load_full()).clone();
    on_disk.recorder.interval = 47;
    vigilrec_config::save(&on_disk, &path).unwrap();
    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();

    let out = editor.replace_from_disk().unwrap();
    assert!(out.changed);
    assert_eq!(out.version, 1, "热重载要推进版本号，否则前端乐观锁永远 409");
    assert_eq!(store.load_full().recorder.interval, 47);

    // **不落盘**：文件 mtime 不该被这次热重载刷新，否则 watcher 会被自己
    // 的回写再触发一轮（虽然下一轮会因「相等」直接返回，但日志全是噪音）。
    let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after, "热重载不该回写配置文件");
}

#[test]
fn replace_from_disk_is_noop_when_file_matches_snapshot() {
    let (store, dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let path = dir.path().join("config.yml");
    vigilrec_config::save(&store.load_full(), &path).unwrap();
    // 程序自己 `save()` 触发的回声：文件内容与快照一致，必须报未变更。
    let before = editor.version();
    let out = editor.replace_from_disk().unwrap();
    assert!(!out.changed, "内容相同必须报未变更");
    assert_eq!(out.version, before, "未变更不取号——这是打断自触发环的关键");
}

#[test]
fn replace_from_disk_keeps_old_snapshot_on_broken_yaml() {
    let (store, dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let path = dir.path().join("config.yml");
    // 手改最容易错的地方：缩进写坏。
    std::fs::write(&path, "rpc:\n  bind: [oops\n").unwrap();

    let err = editor.replace_from_disk().unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    // 旧快照仍在用：手改写错不该把运行态改坏。
    assert_eq!(store.load_full().recorder.interval, 20);
    assert_eq!(editor.version(), 0, "失败不取号");
}

#[test]
fn replace_from_disk_rejects_invalid_config() {
    let (store, dir) = store();
    let editor = ConfigEditor::new(store.clone());
    // 语法合法但语义非法：空 staging 过不了 `validate`。
    let mut on_disk = (*store.load_full()).clone();
    on_disk.output.staging = "   ".into();
    vigilrec_config::save(&on_disk, dir.path().join("config.yml")).unwrap();

    let err = editor.replace_from_disk().unwrap_err();
    assert_eq!(err.code(), "config.bad_value");
    assert_ne!(store.load_full().output.staging.trim(), "");
}

#[test]
fn editor_replace_whole_config() {
    let (store, _dir) = store();
    let editor = ConfigEditor::new(store.clone());
    let mut next = (*store.load_full()).clone();
    next.recorder.interval = 99;
    let outcome = editor.replace(next).unwrap();
    assert!(outcome.changed);
    assert_eq!(store.load_full().recorder.interval, 99);
    // 无变化时不取号
    let same = (*store.load_full()).clone();
    let outcome = editor.replace(same).unwrap();
    assert!(!outcome.changed);
}

#[test]
fn snapshot_masks_credentials_and_limits_events() {
    let mut cfg = cfg_with_rooms();
    cfg.agora.token = "super-secret".into();
    cfg.platforms_cfg.get_mut("baoyu").unwrap().password = "pw123456".into();
    let mut bus = EventBus::new(64);
    for i in 0..(SNAPSHOT_EVENT_LIMIT + 10) {
        let mut e = crate::events::BusEvent::new(
            crate::events::EventLevel::Info,
            crate::events::NotifyCategory::System,
            "k",
            i as i64,
        );
        e.at_ms = i as i64;
        bus.publish(e);
    }
    let snap = build_snapshot(&cfg, Some(&bus), 7);
    assert_eq!(snap.config_version, 7);
    assert_eq!(snap.events.len(), SNAPSHOT_EVENT_LIMIT);
    let settings = snap.settings.to_string();
    assert!(!settings.contains("super-secret"), "凭据不得出现在快照里");
    assert!(!settings.contains("pw123456"));
    let baoyu = snap.platforms.iter().find(|p| p.id == "baoyu").unwrap();
    assert!(baoyu.has_credential, "只给布尔");
    assert_eq!(snap.rooms.len(), 2);
}

#[test]
fn platform_view_counts_active_identity_as_configured() {
    let mut p = vigilrec_config::PlatformConfig {
        enabled: true,
        ..Default::default()
    };
    assert!(!PlatformView::from_config("duocai", &p).has_credential);
    p.extra.insert(
        vigilrec_config::PlatformConfig::ACTIVE_IDENTITY_KEY.to_string(),
        "member".to_string(),
    );
    assert!(
        PlatformView::from_config("duocai", &p).has_credential,
        "短信/游客登录写入 active_identity 后不能再显示未配置"
    );
}

#[test]
fn snapshot_without_bus_is_empty_events() {
    let cfg = cfg_with_rooms();
    let snap = build_snapshot(&cfg, None, 0);
    assert!(snap.events.is_empty());
}

#[test]
fn room_view_reports_default_enabled() {
    let cfg = vigilrec_config::RoomConfig::default();
    assert!(RoomView::from_config(&cfg).enabled, "未写 enabled 视为启用");
}

#[test]
fn error_codes_and_statuses_are_stable() {
    assert_eq!(UpdateError::BadPath("x".into()).status(), 400);
    assert_eq!(UpdateError::NotWritable("x".into()).status(), 403);
    assert_eq!(
        UpdateError::BadValue {
            field: "x".into(),
            msg: "y".into()
        }
        .status(),
        400
    );
    assert_eq!(
        UpdateError::VersionConflict {
            submitted: 1,
            current: 2
        }
        .status(),
        409
    );
    assert_eq!(UpdateError::Save("x".into()).status(), 500);
}

#[test]
fn slice_names_match_contract() {
    assert_eq!(SLICE_ROOMS, "rooms");
    assert_eq!(SLICE_PLATFORMS, "platforms");
    assert_eq!(SLICE_SETTINGS, "settings");
    assert_eq!(SLICE_EVENTS, "events");
}
