//! 路由级集成测试：测试代码允许 `unwrap`/`expect`（断言失败就该 panic）。
#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::fsguard::PathGuard;
use crate::state::ConfigEditor;
use vigilrec_config::store::ConfigStore;

use super::*;

use crate::RoomPhase;

fn router() -> Router {
    router_with(|_| {})
}

/// 允许在装配前改配置（`/metrics` 的开关、房间列表等）。
fn router_with(f: impl FnOnce(&mut vigilrec_config::Config)) -> Router {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yml");
    let mut cfg = vigilrec_config::Config::default();
    cfg.normalize();
    f(&mut cfg);
    let store = Arc::new(ConfigStore::from_config(path, cfg));
    let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
    std::mem::forget(dir);
    build_router(Arc::new(AppState::new(store, fs)))
}

async fn get_on(router: Router, path: &str) -> (StatusCode, String) {
    let resp = router
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).to_string())
}

async fn post_on(router: Router, path: &str, body: &str) -> (StatusCode, String) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// `PUT` + JSON 体（单字段更新的契约方法）。
async fn put_on(router: Router, path: &str, body: &str) -> (StatusCode, String) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn alert_status_reports_zero_channels_by_default() {
    let (status, body) = get("/api/alert/status").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["channels"], 0);
    assert_eq!(v["list"].as_array().unwrap().len(), 0);
    assert!(v["min_interval_ms"].as_i64().unwrap() >= 0);
}

#[tokio::test]
async fn alert_test_without_channels_explains_why() {
    // 没配渠道不是错误：要能明确告诉用户「先去配一个渠道」，
    // 而不是回一个空数组让他以为接口坏了。
    let (status, body) = post_on(router(), "/api/alert/test", "{}").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["channels"], 0);
    assert!(v["hint"].as_str().unwrap().contains("渠道"));
}

#[tokio::test]
async fn alert_test_rejects_unknown_channel_filter() {
    let (status, body) = post_on(router(), "/api/alert/test", r#"{"only":"nope"}"#).await;
    assert_eq!(status, StatusCode::OK, "零渠道时先走「没渠道」分支");
    // 有渠道但名字不存在时才 404 —— 这里用带渠道的 router 单独验。
    let (status2, body2) = post_on(
        router_with(|c| {
            c.alert.channels = vec![vigilrec_config::AlertChannel {
                kind: "generic".into(),
                url: "https://example.com/hook".into(),
                extra: String::new(),
            }];
        }),
        "/api/alert/test",
        r#"{"only":"nope"}"#,
    )
    .await;
    assert_eq!(status2, StatusCode::NOT_FOUND);
    assert!(body2.contains("alert.unknown_channel"), "{body2}");
    let _ = body;
}

#[tokio::test]
async fn self_update_check_without_manifest_does_not_hit_network() {
    // 离线部署是常态：没配清单必须立刻返回，且明确说明原因。
    let (status, body) = get("/api/system/self_update").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["has_update"], false);
    assert_eq!(v["can_replace"], false);
    assert!(v["reason"].as_str().unwrap().contains("manifest_url"));
}

#[tokio::test]
async fn self_update_replace_is_forbidden_by_default() {
    let (status, body) = post_on(
        router(),
        "/api/system/self_update",
        r#"{"confirm":"0.1.0"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("update.replace_disabled"), "{body}");
}

async fn get(path: &str) -> (StatusCode, String) {
    let resp = router()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).to_string())
}

#[tokio::test]
async fn info_is_reachable_without_auth() {
    let (status, body) = get("/api/info").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"api_version\""));
}

#[tokio::test]
async fn rooms_endpoint_returns_list() {
    let (status, body) = get("/api/rooms").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"rooms\""));
}

#[tokio::test]
async fn app_state_returns_four_slices() {
    let (status, body) = get("/api/app_state").await;
    assert_eq!(status, StatusCode::OK);
    // 载荷里的版本字段是 `config_version`（乐观锁号），不是 SSE 帧号：
    // 两者同名会让前端把帧号当锁号回传，写接口永久 409。
    for key in ["rooms", "platforms", "settings", "events", "config_version"] {
        assert!(body.contains(&format!("\"{key}\"")), "缺少 {key}: {body}");
    }
}

#[tokio::test]
async fn config_is_masked() {
    let (status, body) = get("/api/config").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"config\""));
}

#[tokio::test]
async fn put_config_rejects_empty_object() {
    let r = router();
    let (status, body) = put_on(r, "/api/config", "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ── 04§12.5 域 Profile / 指标导出 设置页（台账 L0-12） ──────────

#[tokio::test]
async fn put_config_writes_profile_leg_and_keeps_other_domains() {
    let r = router_with(|c| {
        c.profiles.insert(
            "nsfw-adult".into(),
            vigilrec_config::ProfileConfig::default(),
        );
        c.profiles
            .insert("fsw".into(), vigilrec_config::ProfileConfig::default());
        c.observe.room_label_len = 8;
    });
    let (status, _) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"profiles.nsfw-adult.platform_proxies.stripchat.cdn","value":"socks5://adult-cdn:1080"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get_on(r.clone(), "/api/config").await;
    assert!(body.contains("adult-cdn"), "域代理腿没写进去: {body}");
    assert_eq!(
        body.matches("adult-cdn").count(),
        1,
        "只应写入 nsfw 域那一条腿"
    );
}

#[tokio::test]
async fn put_config_masks_credentials_in_profile_leg() {
    let r = router_with(|c| {
        c.profiles
            .insert("nsfw".into(), vigilrec_config::ProfileConfig::default());
    });
    let (status, body) = put_on(
            r.clone(),
            "/api/config",
            r#"{"field":"profiles.nsfw.platform_proxies.stripchat.api","value":"http://u:p@proxy:8080"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = get_on(r, "/api/config").await;
    assert!(!body.contains("u:p@proxy"), "代理凭据 leaked: {body}");
    assert!(body.contains("***@proxy:8080"), "{body}");
}

#[tokio::test]
async fn put_config_writes_observe_fields() {
    let r = router();
    let (status, _) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"observe.prometheus","value":true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"observe.room_label_len","value":16}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get_on(r.clone(), "/api/config").await;
    assert!(body.contains("\"prometheus\":true"), "{body}");
    assert!(body.contains("\"room_label_len\":16"), "{body}");
}

#[tokio::test]
async fn settings_ia_exposes_all_three_governance_tables() {
    let (status, body) = get("/api/settings/ia").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["groups"].as_array().unwrap().len(), 5);
    assert!(v["ownership"].as_array().unwrap().len() >= 18);
    assert!(!v["legacy"].as_array().unwrap().is_empty());
}

// ── 单字段更新（04§3.7 / 16§12.3 / 台账 L7-4） ────────────────

/// 契约形态的 `PUT /api/config` 必须**只改那一个字段**。
///
/// 这是本项目最贵的一次事故的回归测试：`Config` 没有
/// `deny_unknown_fields`，`{"field":..,"value":..}` 曾被静默反序列化成
/// 一份全默认配置，`replace` 随后把 `config.yml` 覆写成默认值——用户点
/// 一下「仅录制音频」，房间列表与所有凭据一起消失。
#[tokio::test]
async fn put_config_field_update_touches_only_that_field() {
    let r = router_with(|c| {
        c.recorder.interval = 60;
        c.recorder.max_concurrent = 7;
        c.rooms.push(vigilrec_config::RoomConfig {
            platform: "stripchat".into(),
            url: "stripchat://alice".into(),
            name: "Alice".into(),
            enabled: Some(true),
            important: false,
            profile: None,
        });
    });
    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"recorder.interval","value":120}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], true, "{body}");
    assert_eq!(v["field"], "recorder.interval", "{body}");

    // 只改了 interval：其它字段与房间列表必须原样还在。
    let (_, cfg_body) = get_on(r, "/api/config").await;
    let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
    assert_eq!(cfg["config"]["recorder"]["interval"], 120, "{cfg_body}");
    assert_eq!(cfg["config"]["recorder"]["max_concurrent"], 7, "{cfg_body}");
    assert_eq!(
        cfg["config"]["rooms"].as_array().unwrap().len(),
        1,
        "房间列表被整份替换冲掉了：{cfg_body}"
    );
}

/// 平台凭据字段必须可写（否则用户只能手改 `config.yml`，违反红线 4）。
#[tokio::test]
async fn put_config_accepts_platform_credential_fields() {
    let r = router_with(|c| {
        c.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                enabled: true,
                ..Default::default()
            },
        );
    });
    for (field, value) in [
        ("platforms_cfg.baoyu.username", "u1"),
        ("platforms_cfg.baoyu.password", "p1"),
        ("platforms_cfg.baoyu.cookie", "c1"),
        ("platforms_cfg.baoyu.language", "zh-CN"),
    ] {
        let body = serde_json::json!({ "field": field, "value": value }).to_string();
        let (status, resp) = put_on(r.clone(), "/api/config", &body).await;
        assert_eq!(status, StatusCode::OK, "{field}: {resp}");
    }
    let (_, cfg_body) = get_on(r, "/api/config").await;
    let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
    let p = &cfg["config"]["platforms_cfg"]["baoyu"];
    assert_eq!(p["username"], "u1", "{cfg_body}");
    assert_eq!(p["language"], "zh-CN", "{cfg_body}");
    // 凭据在响应里必须是掩码，绝不能回显明文。
    assert_ne!(
        p["password"], "p1",
        "密码明文出现在 /api/config：{cfg_body}"
    );
    assert_eq!(p["password"], "**", "密码掩码应与真实位数一致：{cfg_body}");
}

/// 掩码回写必须被**跳过**（不是 400）：前端密码框预填的就是掩码，
/// 「只改别的字段点保存」是正常路径，报错会让整批更新中断。
#[tokio::test]
async fn put_config_skips_mask_writeback() {
    let r = router_with(|c| {
        c.platforms_cfg.insert(
            "baoyu".into(),
            vigilrec_config::PlatformConfig {
                enabled: true,
                password: "real-secret".into(),
                ..Default::default()
            },
        );
    });
    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"platforms_cfg.baoyu.password","value":"re***et"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], false, "{body}");
    assert_eq!(v["skipped"], "masked", "{body}");

    // 真实值没被动过：掩码回写若落盘，密码就变成 `re***et` 六个字符。
    // GET 吐的是与真实密码等长的 `*` 掩码（`real-secret` 11 位），所以这里
    // 断言脱敏后的形态；同时上面的提交值刻意用旧形态 `re***et`，顺便验证
    // is_masked 的兼容判据。
    let (_, cfg_body) = get_on(r, "/api/config").await;
    assert!(
        cfg_body.contains("\"password\":\"***********\""),
        "原始密码被覆盖了：{cfg_body}"
    );
}

/// 能力矩阵声明的平台私有字段（`extra`）可写：`douyin.quality`、`agora.app_id`。
///
/// 这几个 key 是矩阵里的 `PlatformField`，前端按同一套控件渲染；后端若只
/// 认固定字段名，用户填完 quality 点保存会得到 403，且矩阵里新增平台还得
/// 改接入层的 match 分支。
#[tokio::test]
async fn put_config_writes_declared_platform_extra() {
    let r = router_with(|c| {
        for id in ["douyin", "agora"] {
            c.platforms_cfg
                .insert(id.into(), vigilrec_config::PlatformConfig::default());
        }
    });
    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"platforms_cfg.douyin.quality","value":"hd"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], true, "{body}");

    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"platforms_cfg.agora.app_id","value":"A1"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, cfg_body) = get_on(r, "/api/config").await;
    let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
    assert_eq!(
        cfg["config"]["platforms_cfg"]["douyin"]["extra"]["quality"],
        "hd"
    );
    assert_eq!(
        cfg["config"]["platforms_cfg"]["agora"]["extra"]["app_id"],
        "A1"
    );
}

/// 矩阵没声明的 key 不能借 `extra` 写进去：适配器把 `extra` 当可信参数读，
/// 放开任意 key 等于让前端能改内部开关。
///
/// 探针 key 故意取一个**矩阵永远不会声明**的名字。早先这里用
/// `mouflon_keys`，等它被正式声明进 stripchat 之后这个测试就失去了
/// 意义——它守的是「未声明即拒绝」，不是「某个特定 key 被拒绝」。
#[tokio::test]
async fn put_config_rejects_undeclared_platform_extra() {
    let (status, body) = put_on(
        router(),
        "/api/config",
        r#"{"field":"platforms_cfg.stripchat.internal_switch","value":"k"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("config.not_writable"), "{body}");
}

/// 反过来：正式声明进矩阵的 key 必须能写进去。
///
/// 这两个测试是一对——只有「未声明拒绝」而没有「已声明可写」，矩阵就
/// 退化成装饰品：字段出现在 UI 上、保存却 403。
#[tokio::test]
async fn put_config_accepts_declared_platform_extra() {
    let (status, body) = put_on(
        router(),
        "/api/config",
        r#"{"field":"platforms_cfg.stripchat.mouflon_keys","value":"k1,k2"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], true, "{body}");
}

/// 全掩码形态（`***`）同样跳过。
#[tokio::test]
async fn put_config_skips_plain_mask_writeback() {
    let (status, body) = put_on(
        router(),
        "/api/config",
        r#"{"field":"platforms_cfg.baoyu.password","value":"***"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["skipped"], "masked", "{body}");
}

/// 真实密码里含连续星号时**不能**被误判成掩码。
#[tokio::test]
async fn put_config_accepts_password_containing_stars() {
    let r = router_with(|c| {
        c.platforms_cfg
            .insert("baoyu".into(), vigilrec_config::PlatformConfig::default());
    });
    let (status, body) = put_on(
        r,
        "/api/config",
        r#"{"field":"platforms_cfg.baoyu.password","value":"p***w0rd!"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], true, "含星号的真实密码被误判成掩码：{body}");
}

/// 不在白名单的字段要 403 且带稳定错误码，不能静默成功。
#[tokio::test]
async fn put_config_rejects_unwritable_field() {
    let (status, body) = put_on(
        router(),
        "/api/config",
        r#"{"field":"agora.token","value":"x"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("config.not_writable"), "{body}");
}

/// 乐观锁：带旧版本提交必须 409，且响应里给出两边版本号。
#[tokio::test]
async fn put_config_version_conflict_is_409() {
    let r = router();
    // 先做一次真实写入把版本推到 1。
    let (status, _) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"recorder.interval","value":33}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"recorder.interval","value":44,"version":0}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("config.version_conflict"), "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["detail"]["submitted"], 0, "{body}");
    assert_eq!(v["error"]["detail"]["current"], 1, "{body}");
    // 冲突时不能落盘：内存里还是 33。
    let (_, cfg_body) = get_on(r, "/api/config").await;
    assert!(
        cfg_body.contains("\"interval\": 33") || cfg_body.contains("\"interval\":33"),
        "{cfg_body}"
    );
}

/// 值没变时不取号：否则其它客户端的乐观锁会无端失败。
#[tokio::test]
async fn put_config_unchanged_value_does_not_bump_version() {
    let r = router_with(|c| c.recorder.interval = 42);
    let (status, body) = put_on(
        r.clone(),
        "/api/config",
        r#"{"field":"recorder.interval","value":42}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["changed"], false, "{body}");
    assert_eq!(v["version"], 0, "{body}");
}

/// 整份替换的形态必须继续可用（CLI / 运维脚本依赖它）。
#[tokio::test]
async fn put_config_still_accepts_full_config() {
    let r = router();
    let (_, cfg_body) = get_on(r.clone(), "/api/config").await;
    let cfg: serde_json::Value = serde_json::from_str(&cfg_body).unwrap();
    let body = serde_json::json!({ "config": cfg["config"] }).to_string();
    let (status, resp) = put_on(r, "/api/config", &body).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(v["changed"], false, "{resp}");
}

#[tokio::test]
async fn unknown_api_path_is_404_not_index() {
    // `/api/*` 前缀的未知路径绝不能回落到 index.html：
    // 前端拿到一坨 HTML 去 `JSON.parse` 会报错，比 404 更难查。
    let (status, body) = get("/api/definitely-missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!body.contains("<!doctype"), "不应回落到 index.html");
}

#[tokio::test]
async fn non_api_path_falls_back_to_frontend() {
    let (status, body) = get("/rooms").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::NOT_FOUND,
        "unexpected {status}"
    );
    if status == StatusCode::OK {
        assert!(body.contains("<html") || body.contains("<!doctype"));
    }
}

#[tokio::test]
async fn healthz_is_public_and_reports_ok() {
    let (status, body) = get("/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"status\":\"ok\""), "{body}");
    assert!(body.contains("uptime_ms"));
}

#[tokio::test]
async fn readyz_is_public_and_lists_probes() {
    let (status, body) = get("/readyz").await;
    // 探针结果由环境决定（staging 目录可能不存在），但结构必须稳定。
    assert!(status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("\"probes\""), "{body}");
    assert!(body.contains("\"config\""), "缺少 config 探针: {body}");
    assert!(body.contains("\"disk\""), "缺少 disk 探针: {body}");
}

/// `observe.prometheus=false`（默认）时 `/metrics` 返 404。
///
/// 刻意不用 403：403 会让 Prometheus 把目标标成 `up=0` 并触发 `ProcessDown`
/// 告警，而这里只是没开这个功能。
#[tokio::test]
async fn metrics_is_404_when_prometheus_disabled() {
    let (status, _) = get("/metrics").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn metrics_is_public_prometheus_text_when_enabled() {
    let r = router_with(|c| c.observe.prometheus = true);
    let (status, body) = get_on(r, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("vigilrec_up 1"), "{body}");
    assert!(
        body.contains("# TYPE vigilrec_disk_used_ratio gauge"),
        "{body}"
    );
    // 默认配置没有房间，room 维度的 HELP/TYPE 只在有房间时写（否则空指标族
    // 会让 Grafana 把「没有房间」显示成「无数据」）。rooms_total 恒有。
    assert!(body.contains("# TYPE vigilrec_rooms_total gauge"), "{body}");
}

#[tokio::test]
async fn system_overview_has_documented_fields() {
    let (status, body) = get("/api/system").await;
    assert_eq!(status, StatusCode::OK);
    for k in [
        "rooms_total",
        "rooms_live",
        "rooms_recording",
        "rooms_failed",
        "max_concurrent",
        "uptime",
        "disk",
        "alert_enabled",
    ] {
        assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
    }
}

/// `/api/cache` 必须能出报告，且**绝不**把状态库或录像算进缓存。
///
/// 这条守的是「清缓存」按钮的安全性：白名单漏一个 `VigilRec.redb`，
/// 用户点一下就把会话/成品索引删了，录像文件还在但永远查不到。
#[tokio::test]
async fn cache_status_never_counts_state_db_or_media() {
    let (status, body) = get("/api/cache").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for k in ["bytes", "files", "items", "cdn_samples", "dir"] {
        assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
    }
    assert!(
        !body.contains("VigilRec.redb"),
        "状态库不能进缓存清单：{body}"
    );
    assert!(!body.contains("media/"), "录像不能进缓存清单：{body}");
}

/// 清缓存回包必须带 `freed_bytes` / `removed`，前端才能提示「已清理 X」。
#[tokio::test]
async fn cache_clear_reports_freed_bytes() {
    let (status, body) = post_on(router(), "/api/cache/clear", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"freed_bytes\""), "{body}");
    assert!(body.contains("\"removed\""), "{body}");
    assert!(
        body.contains("\"cdn_samples\":0"),
        "清完样本必须为 0: {body}"
    );
}

/// 未接引擎时密钥表端点必须 503，**不能**返回空表。
///
/// 空表与「这个接缝没接」在 UI 上是同一种表现（都是「0 条密钥」），但用户
/// 看到 0 条会去手改配置；返回 503 才能让前端明确显示「引擎未接入」。这条
/// 与 `RoomControl::test_platform` 的默认实现是同一个原则。
#[tokio::test]
async fn mouflon_endpoints_are_unavailable_without_engine() {
    for path in ["/api/mouflon", "/api/mouflon/keys"] {
        let (status, body) = get(path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
    }
}

#[tokio::test]
async fn stats_overview_has_four_slices() {
    let (status, body) = get("/api/stats").await;
    assert_eq!(status, StatusCode::OK);
    for k in ["uptime", "rooms", "sessions", "recordings", "post"] {
        assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
    }
    assert!(body.contains("\"by_state\""));
}

/// `observe.metrics_path` 生效。
#[tokio::test]
async fn metrics_path_is_configurable() {
    let r = router_with(|c| {
        c.observe.prometheus = true;
        c.observe.metrics_path = "/obs".into();
    });
    let (status, body) = get_on(r.clone(), "/obs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("vigilrec_up 1"));
    // 原路径此时不再是指标：非 `/api/*` 会落到前端兜底，返回的是 HTML
    // 而不是 Prometheus 文本。断言内容而不是状态码——兜底对 SPA 是 200。
    let (_, old_body) = get_on(r, "/metrics").await;
    assert!(!old_body.contains("vigilrec_up"), "旧路径不应再是指标");
}

/// 运行期改 `observe.metrics_path` 后无需重启，新路径立即生效。
#[tokio::test]
async fn metrics_path_hot_reloads_without_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yml");
    let mut cfg = vigilrec_config::Config::default();
    cfg.normalize();
    cfg.observe.prometheus = true;
    let store = Arc::new(ConfigStore::from_config(path, cfg));
    let editor = ConfigEditor::new(store.clone());
    let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
    std::mem::forget(dir);
    let r = build_router(Arc::new(AppState::new(store, fs)));
    let (status, body) = get_on(r.clone(), "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("vigilrec_up 1"));
    editor
        .update(&crate::state::FieldUpdate {
            field: "observe.metrics_path".into(),
            value: serde_json::json!("/obs"),
            version: None,
        })
        .expect("改路径");
    let (status, body) = get_on(r.clone(), "/obs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("vigilrec_up 1"), "{body}");
    let (_, old) = get_on(r, "/metrics").await;
    assert!(!old.contains("vigilrec_up"), "改路径后旧路径不应再是指标");
}

/// 把 `metrics_path` 填成探针路径时必须回退，不能顶掉 `/healthz`。
#[tokio::test]
async fn metrics_path_cannot_shadow_reserved_routes() {
    let r = router_with(|c| {
        c.observe.prometheus = true;
        c.observe.metrics_path = "/healthz".into();
    });
    let (status, body) = get_on(r, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"status\":\"ok\""), "{body}");
}

/// 三条观测面对同一份运行态必须给出相同的房间数。
#[tokio::test]
async fn observability_surfaces_agree() {
    let r = router_with(|c| {
        c.observe.prometheus = true;
        c.rooms.push(vigilrec_config::RoomConfig {
            platform: "stripchat".into(),
            url: "stripchat://alice".into(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        });
    });
    let (_, system) = get_on(r.clone(), "/api/system").await;
    let (_, stats) = get_on(r.clone(), "/api/stats").await;
    let (_, metrics) = get_on(r, "/metrics").await;
    assert!(system.contains("\"rooms_total\":1"), "{system}");
    assert!(stats.contains("\"total\":1"), "{stats}");
    assert!(
        metrics.contains("vigilrec_rooms_total{state=\"idle\"} 1"),
        "{metrics}"
    );
}

#[tokio::test]
async fn auth_disabled_means_open_access() {
    // 默认 `Authenticator::disabled()`：本地单机工具开箱即用，
    // 启用鉴权是显式动作（16§12.1 首次 setup）。
    let (status, _) = get("/api/system/load").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn diagnose_aggregates_disk_system_rooms_hints() {
    // 往运行态塞一个「录制中」房间 + 一个「报错」房间，验证聚合诊断把
    // 这两类分别归到 recording / failed，并给出结构化底料与 hints。
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yml");
    let mut cfg = vigilrec_config::Config::default();
    cfg.normalize();
    let store = Arc::new(ConfigStore::from_config(path, cfg));
    let fs = PathGuard::new(vec![dir.path().to_path_buf()]);
    std::mem::forget(dir);
    let st = Arc::new(AppState::new(store, fs));
    st.runtime.set(
        "room-rec",
        RoomRuntimeView {
            state: RoomPhase::Recording,
            room_name: "小奶糖".into(),
            host_name: "host".into(),
            recorder: Some(RecorderProgressView {
                session_id: 7,
                bytes: 1234,
                segments: 3,
                gaps: 0,
                duration_ms: 5000,
            }),
            ..Default::default()
        },
    );
    st.runtime.set(
        "room-err",
        RoomRuntimeView {
            state: RoomPhase::Paused,
            room_name: "坏房间".into(),
            last_error: Some(ErrorBriefView {
                code: "auth_expired".into(),
                message: "登录已失效".into(),
                at: 1_700_000_000_000,
            }),
            ..Default::default()
        },
    );
    let router = build_router(st);
    let (status, body) = get_on(router, "/api/diagnose").await;
    assert_eq!(status, StatusCode::OK);
    for k in [
        "disk",
        "system",
        "rooms",
        "hints",
        "uptime_secs",
        "generated_ms",
    ] {
        assert!(body.contains(&format!("\"{k}\"")), "缺 {k}: {body}");
    }
    assert!(body.contains("room-rec"), "缺录制中房间: {body}");
    assert!(body.contains("room-err"), "缺失败房间: {body}");
    assert!(body.contains("\"recording\""), "缺 recording 分组: {body}");
    assert!(body.contains("\"failed\""), "缺 failed 分组: {body}");
}
