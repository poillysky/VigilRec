//! 配置读写处理器（整份替换 / 单字段更新 / YAML 原文）。

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};

use crate::error::{codes, ApiError, ApiResult};
use crate::fs_watch::ChangeKind;

use super::super::reload::{reload_ech, reload_lifecycle, reload_notify, reload_proxy};
use super::super::state::AppState;

// ----------------------------------------------------------------- config

/// `GET /api/config`：**已脱敏**的整份配置。
pub(crate) async fn get_config(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.config.store().load_full();
    let masked = cfg.masked();
    Json(json!({
        "config": serde_json::to_value(&masked).unwrap_or(Value::Null),
        "version": st.config.version(),
    }))
}

/// `PUT /api/config`：**两种请求体形态共用一个端点**。
///
/// # 形态一：单字段原子更新（契约 `04§3.7` / `16§12.3`）
///
/// body 是 `{"field": "...", "value": ..., "version": ...}`，走
/// [`crate::state::ConfigEditor::update`]：只改这一个字段、带乐观锁、不碰其它
/// 并发改动。**这是前端唯一在用的形态**（`web/src/api/client.ts` 的
/// `updateField`），也是文档 `04§3.7` 点名的契约。
///
/// # 形态二：整份替换（保留给 CLI / 运维脚本）
///
/// body 是裸配置对象，或 `{"config": {...}}`。走
/// [`crate::state::ConfigEditor::replace`]。
///
/// # 为什么必须分流
///
/// `Config` 没有 `deny_unknown_fields`，所以 `{"field":"a","value":1}` 会被
/// 静默反序列化成**一份全默认配置**——`replace` 随后把 `config.yml` 覆盖成
/// 默认值。用户点一下「仅录制音频」开关，整个配置（房间、凭据、代理）就没了。
/// 判据取「顶层同时含 `field` 且含 `value`」：整份配置里没有叫 `field` 的段，
/// 也不会有人把房间列表写成 `value`，所以这个判据不会误伤形态二。
/// 04§12.4/§12.5 三张治理表的机器可读镜像；纯静态，不读配置。
pub async fn settings_ia() -> Json<serde_json::Value> {
    Json(vigilrec_config::layering::ia_snapshot())
}

pub(crate) async fn put_config(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    if let Some(update) = parse_field_update(&body)? {
        return put_field_update(&st, update);
    }
    // 空对象整份替换会把 config.yml 覆成一套全默认值（房间/凭据/代理全没）——
    // 明确 400 拒绝，别把一次误发的空请求当成「恢复默认值」。
    let empty = match body.get("config") {
        Some(v) => v.as_object().is_some_and(|o| o.is_empty()),
        None => body.as_object().is_some_and(|o| o.is_empty()),
    };
    if empty {
        return Err(ApiError::bad_request(
            codes::CONFIG_BAD_VALUE,
            "配置请求体为空（{}）：拒绝整份替换；如需恢复默认值请显式提交完整配置",
        ));
    }
    if contains_mask(&body) {
        return Err(ApiError::bad_request(
            codes::CONFIG_MASKED_PAYLOAD,
            "提交的配置含脱敏占位符 `***`，整份替换会覆盖真实凭据；请改用单字段更新",
        ));
    }
    let raw = body.get("config").cloned().unwrap_or(body);
    let cfg: vigilrec_config::Config = serde_json::from_value(raw).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_VALUE, format!("配置解析失败：{e}"))
    })?;
    let out = st.config.replace(cfg)?;
    // 配置落盘即文件变更：SSE 推 fs-change，前端据此刷新列表而非轮询。
    st.publish_fs_change(st.config.store().path().to_path_buf(), ChangeKind::Modified);
    let reloaded = reload_notify(&st);
    // 代理热加载失败不该让整个配置保存失败：配置本身可能已经落盘（用户改的
    // 是别的字段），回滚配置会让「只是顺手点保存」变成配置丢失。
    let proxy = reload_proxy(&st)
        .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
        .map_err(|e| e.to_string());
    // `net.ech_hosts` / `net.browser_profile`：下一次探测起用新池，在途录制不打断。
    reload_ech(&st);
    reload_lifecycle(&st);
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "notify": reloaded,
        "proxy": proxy,
    })))
}

/// 判定请求体是不是单字段更新形态，是则解析出来。
///
/// 只有**顶层同时含 `field` 与 `value`** 才算：这是 `04§3.7` 的 body 形状。
/// 判据刻意不用「含 `field` 就够了」——那样一个手滑写成
/// `{"field":"x"}`（漏了 value）的整份配置会被当成单字段更新，得到一条
/// 莫名其妙的 400，而正确的反馈是「配置解析失败：缺少 rooms」。
fn parse_field_update(body: &Value) -> ApiResult<Option<crate::state::FieldUpdate>> {
    let obj = match body.as_object() {
        Some(o) => o,
        None => return Ok(None),
    };
    if !obj.contains_key("field") || !obj.contains_key("value") {
        return Ok(None);
    }
    let update: crate::state::FieldUpdate = serde_json::from_value(body.clone()).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_PATH, format!("字段更新体非法：{e}"))
    })?;
    Ok(Some(update))
}

/// 执行一次单字段更新并返回契约响应。
///
/// 响应体与整份替换保持同形（`changed`/`version`/`notify`/`proxy`），前端
/// `UpdateOutcome` 只读前三个，多给的字段不会破契约。
fn put_field_update(st: &AppState, update: crate::state::FieldUpdate) -> ApiResult<Json<Value>> {
    // 掩码回写：前端拿到的是 `***`（旧版服务端可能为 `ab***yz`），原样提交回来会把真实凭据覆盖成星号。
    //
    // 这里**静默跳过而不是报错**，因为这是前端正常路径：`PlatformConfigModal`
    // 的 draft 初值就是已脱敏快照，用户「只改 language 点保存」时密码框里预填
    // 的正是掩码。若返 400，整批字段更新会在密码那一项中断，用户看到的是
    // 「平台配置保存失败」而真正的原因藏在第五个字段里。跳过的语义与「留空
    // 表示不修改」（输入框 placeholder 的承诺）一致。
    if crate::state::is_mask_writeback(&update.value) {
        return Ok(Json(json!({
            "changed": false,
            "version": st.config.version(),
            "field": update.field,
            "skipped": "masked",
            "notify": Value::Null,
            "proxy": Value::Null,
        })));
    }
    let out = st.config.update(&update)?;
    // 只有真的改动了才热重载：`changed:false` 意味着磁盘和内存都没动，
    // 重建通知渠道/代理腿纯属浪费，还会打断在途扇出。
    let (reloaded, proxy) = if out.changed {
        st.publish_fs_change(st.config.store().path().to_path_buf(), ChangeKind::Modified);
        let n = reload_notify(st);
        let p = reload_proxy(st)
            .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
            .map_err(|e| e.to_string());
        // 单字段更新是前端唯一在用的形态：`net.ech_hosts` 就是从这里热生效。
        reload_ech(st);
        // 改了 `profiles.*`/`recorder.min_file_size_mb` 就得让域水位跟上新阈值，
        // 否则新配的 stop_pct 要等到重启才生效。
        reload_lifecycle(st);
        (n, p)
    } else {
        (None, Ok(Value::Null))
    };
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "field": out.field,
        "notify": reloaded,
        "proxy": proxy,
    })))
}

/// `GET /api/raw-config`：原文 YAML（**凭据已脱敏**）。
pub(crate) async fn get_raw_config(State(st): State<Arc<AppState>>) -> ApiResult<String> {
    let cfg = st.config.store().load_full();
    let masked = cfg.masked();
    let text = serde_yaml::to_string(&masked)
        .map_err(|e| ApiError::internal(format!("配置序列化失败：{e}")))?;
    Ok(text)
}

/// `PUT /api/raw-config`：按 YAML 原文整份替换。
pub(crate) async fn put_raw_config(
    State(st): State<Arc<AppState>>,
    body: String,
) -> ApiResult<Json<Value>> {
    if body.contains(crate::state::MASK_TOKEN) {
        return Err(ApiError::bad_request(
            codes::CONFIG_MASKED_PAYLOAD,
            "提交的配置含脱敏占位符 `***`，整份替换会覆盖真实凭据",
        ));
    }
    let cfg: vigilrec_config::Config = serde_yaml::from_str(&body).map_err(|e| {
        ApiError::bad_request(codes::CONFIG_BAD_VALUE, format!("YAML 解析失败：{e}"))
    })?;
    let out = st.config.replace(cfg)?;
    let _ = reload_notify(&st);
    reload_lifecycle(&st);
    let proxy = reload_proxy(&st)
        .map(|r| json!({ "generation": r.generation, "changed": r.changed.len() }))
        .map_err(|e| e.to_string());
    reload_ech(&st);
    Ok(Json(json!({
        "changed": out.changed,
        "version": out.version,
        "proxy": proxy,
    })))
}

/// 递归查找掩码占位符。
///
/// 认 [`vigilrec_config::mask::is_masked`] 的两种形态（`***` 与 `ab***yz`）：
/// 只比 `== "***"` 会漏掉带首尾的掩码，而 `/api/config` 吐出来的密码字段
/// 正是后者——整份写回时漏判一次就等于销毁全部凭据。
pub(crate) fn contains_mask(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            vigilrec_config::mask::is_masked(s) || vigilrec_config::mask::has_masked_userinfo(s)
        }
        Value::Array(items) => items.iter().any(contains_mask),
        Value::Object(map) => map.values().any(contains_mask),
        _ => false,
    }
}
