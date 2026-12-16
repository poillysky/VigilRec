//! 直播转发信息面（Rex 模块用）：`docs/02-数据模型与配置契约.md` §3.2。
//!
//! 生成「一个平台一个列表 + 平台分类筛选」的 Rex 单文件模块，数据面直接复用
//! 既有平台候选接口（`/api/platforms/{id}/candidates`），播放走 `/live`
//! （见 `crates/app/src/relay.rs`），因此 Rex 里看到的是**所有平台的全量
//! 直播间**，而不是只配置进 VigilRec 的房间。
//!
//! 模块生成在服务端完成：平台能力矩阵 + 添加模型（selector/选项）在生成时
//! 拍平成 Rex 的 `modules[].params` 枚举项，动态选项源（子平台 / 地区 /
//! SOOP 分类）也在生成时拉取一次（短缓存）。

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

use vigilrec_sources::add_model::{add_model_for, SelectorKind, SelectorOption, SelectorOptions};

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

/// 受保护路由：房间清单 + 生成给前端展示的导入链接。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/relay/rooms", get(list_rooms))
        .route("/api/relay/rex-url", get(rex_url))
}

/// 公开路由：Rex 直接按链接导入的模块源码与 `.rex` 合集清单。
///
/// 对应 MorePlay 的 `/bridge/widget.js` 与 `/bridge/widgets.rex`：Rex 导入时
/// 不带登录态，必须放在鉴权层外。模块源码里内嵌当前 `relay.token`（只用于
/// 转发只读接口与流地址），因此不需要把令牌暴露在导入链接里。
pub fn public_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/relay/rex.js", get(rex_module))
        .route("/api/relay/widgets.rex", get(rex_collection))
}

/// 动态选项缓存（平台 id + 生成时间 → 平台目录）。
///
/// 动态源里有上游 HTTP 请求（鲍鱼子平台 / BIGO 地区 / SOOP 分类），每次导入
/// 都现拉会让模块加载变慢甚至超时；5 分钟内复用上一份目录。
static CATALOG_CACHE: Mutex<Option<(i64, Arc<Vec<Value>>)>> = Mutex::new(None);
const CATALOG_TTL_MS: i64 = 300_000;

/// `GET /api/relay/rex-url`：返回按当前请求 Host 拼出的 Rex 导入链接。
async fn rex_url(State(st): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    if !cfg.relay.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "relay.disabled",
            "直播间转发未启用",
        ));
    }
    let base = base_url_from_headers(&cfg.relay.public_url, &headers);
    Ok(Json(json!({
        "url": format!("{base}/api/relay/rex.js"),
        "collection_url": format!("{base}/api/relay/widgets.rex"),
    })))
}

/// `GET /api/relay/rooms`：已加入配置的房间清单（兼容旧客户端；Rex 模块不再用它）。
async fn list_rooms(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    if !cfg.relay.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "relay.disabled",
            "直播间转发未启用",
        ));
    }
    let rooms: Vec<Value> = cfg
        .rooms
        .iter()
        .map(|r| {
            let id = vigilrec_state::models::room_id_for(&r.url);
            let rt = st.runtime.get(&id);
            let title = if !rt.host_name.is_empty() {
                rt.host_name.clone()
            } else if !r.name.is_empty() {
                r.name.clone()
            } else if !rt.room_name.is_empty() {
                rt.room_name.clone()
            } else {
                id.clone()
            };
            json!({
                "id": id,
                "name": r.name,
                "platform": r.platform,
                "title": title,
                "host_name": rt.host_name,
                "room_name": rt.room_name,
                "online": rt.online,
                "live_status": rt.live_status,
                "online_kind": rt.online_kind,
                "cover": rt.cover,
                "enabled": r.is_enabled(),
                "armed": rt.armed,
                "stream_path": format!("/stream/{id}"),
            })
        })
        .collect();
    Ok(Json(json!({ "rooms": rooms })))
}

/// `GET /api/relay/rex.js`：生成可导入 Rex 的全平台直播间模块。
async fn rex_module(State(st): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult<Response> {
    let cfg = st.config.store().load_full();
    if !cfg.relay.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "relay.disabled",
            "请先启用直播间转发，再下载 Rex 插件",
        ));
    }
    let base = base_url_from_headers(&cfg.relay.public_url, &headers);
    let catalog = catalog_cached(&st).await;
    let meta = build_metadata(&catalog, &base, cfg.relay.token.trim());
    let js = render_rex_module(&meta, &catalog, &base, cfg.relay.token.trim());
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_DISPOSITION,
                "inline; filename=\"VigilRec-Live.js\"",
            ),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        js,
    )
        .into_response())
}

/// `GET /api/relay/widgets.rex`：Rex 模块合集清单（格式对齐 MorePlay）。
async fn rex_collection(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let cfg = st.config.store().load_full();
    if !cfg.relay.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "relay.disabled",
            "直播间转发未启用",
        ));
    }
    let base = base_url_from_headers(&cfg.relay.public_url, &headers);
    Ok(Json(json!({
        "title": "VigilRec 全平台直播",
        "description": "所有平台的直播间列表、分类与实时观看",
        "widgets": [{
            "id": "app.vigilrec.live",
            "title": "VigilRec 全平台直播",
            "version": "2.0.0",
            "requiredVersion": "0.0.7",
            "description": "VigilRec 全平台直播间列表与实时观看",
            "author": "VigilRec",
            "url": format!("{base}/api/relay/rex.js"),
        }]
    })))
}

/// 取平台目录（带 5 分钟缓存）。
async fn catalog_cached(st: &AppState) -> Arc<Vec<Value>> {
    let now = vigilrec_config::clock::wall_ms();
    {
        let guard = CATALOG_CACHE.lock();
        if let Some((at, catalog)) = guard.as_ref() {
            if now.saturating_sub(*at) < CATALOG_TTL_MS {
                return Arc::clone(catalog);
            }
        }
    }
    let catalog = Arc::new(build_catalog(st).await);
    *CATALOG_CACHE.lock() = Some((vigilrec_config::clock::wall_ms(), Arc::clone(&catalog)));
    catalog
}

/// 从能力矩阵 + 添加模型生成平台目录（只包含具备在线房间列表能力的平台）。
async fn build_catalog(st: &AppState) -> Vec<Value> {
    let mut out = Vec::new();
    for cap in vigilrec_sources::capability::builtin_matrix() {
        let Some(model) = add_model_for(&cap.id) else {
            continue;
        };
        let Some(spec) = model.candidate else {
            continue;
        };
        let mut selectors = Vec::new();
        let mut aggregate_param: Option<String> = None;
        for sel in &spec.selectors {
            let raw_options: Vec<SelectorOption> = match &sel.options {
                SelectorOptions::Static { options } => options.clone(),
                SelectorOptions::Dynamic { source } => {
                    match st.platform.platform_options(&cap.id, source).await {
                        Ok(opts) => opts,
                        Err(e) => {
                            tracing::warn!(
                                platform = %cap.id,
                                source = %source,
                                error = %e,
                                "Rex 目录：动态选项拉取失败，使用空选项"
                            );
                            Vec::new()
                        }
                    }
                }
            };
            let mut seen = HashSet::new();
            let mut options: Vec<Value> = Vec::new();
            for opt in raw_options {
                // 级联源的第一级（大洲/主题）只是分组，不是可提交的筛选值。
                if matches!(sel.kind, SelectorKind::Cascade) && opt.parent.is_none() {
                    continue;
                }
                let value = if opt.value.trim().is_empty() {
                    "__all__".to_string()
                } else {
                    opt.value.trim().to_string()
                };
                if !seen.insert(value.clone()) {
                    continue;
                }
                let label = if opt.label.trim().is_empty() {
                    value.clone()
                } else {
                    opt.label.trim().to_string()
                };
                options.push(json!({ "value": value, "title": label }));
            }
            if options.is_empty() {
                options.push(json!({ "value": "__all__", "title": "全部" }));
            }
            // 叶子分类很多且上游不支持「不限分类」的级联（当前只有 SOOP）：
            // 提供「全部」伪选项，由模块 JS 在前端合并前几个热门分类。
            let aggregate = matches!(sel.kind, SelectorKind::Cascade)
                && sel.key == "tab"
                && options.len() > 100;
            if aggregate {
                options.insert(
                    0,
                    json!({ "value": "__all__", "title": "全部（多分类合并）" }),
                );
                aggregate_param = Some(format!("s_{}", sel.key));
            }
            let mut default = sel.default.trim().to_string();
            if default.is_empty() || default == "__all__" {
                default = "__all__".to_string();
            }
            if !options.iter().any(|o| o["value"] == default) {
                default = "ERR".to_string();
            }
            if default == "ERR" {
                default = options
                    .first()
                    .and_then(|o| o["value"].as_str())
                    .unwrap_or("__all__")
                    .to_string();
            }
            if aggregate {
                default = "__all__".to_string();
            } else if sel.required && default == "__all__" {
                if let Some(real) = options
                    .iter()
                    .find(|o| o["value"].as_str() != Some("__all__"))
                {
                    if let Some(v) = real["value"].as_str() {
                        default = v.to_string();
                    }
                }
            }
            selectors.push(json!({
                "key": sel.key,
                "label": sel.label,
                "param": format!("s_{}", sel.key),
                "default": default,
                "options": options,
            }));
        }
        out.push(json!({
            "id": cap.id,
            "name": cap.name,
            "search": spec.search,
            "selectors": selectors,
            "aggregate": aggregate_param,
        }));
    }
    out
}

/// 生成 `WidgetMetadata`：每个平台一个列表入口，每个 selector 一个枚举参数。
fn build_metadata(catalog: &[Value], base: &str, token: &str) -> Value {
    let mut modules = Vec::new();
    for platform in catalog {
        let pid = platform["id"].as_str().unwrap_or("");
        let pname = platform["name"].as_str().unwrap_or(pid);
        let mut params = vec![
            json!({ "name": "platform", "title": "平台", "type": "constant", "value": pid }),
            json!({ "name": "page", "title": "页码", "type": "page" }),
        ];
        if let Some(selectors) = platform["selectors"].as_array() {
            for sel in selectors {
                let param = sel["param"].as_str().unwrap_or("");
                let label = sel["label"].as_str().unwrap_or("分类");
                let default = sel["default"].as_str().unwrap_or("__all__");
                let options = sel["options"].as_array().cloned().unwrap_or_default();
                if param.is_empty() || options.is_empty() {
                    continue;
                }
                params.push(json!({
                    "name": param,
                    "title": label,
                    "type": "enumeration",
                    "value": default,
                    "enumOptions": options,
                }));
            }
        }
        modules.push(json!({
            "id": format!("platform_{pid}"),
            "title": pname,
            "functionName": "loadPlatformList",
            "cacheDuration": 0,
            "params": params,
        }));
    }
    modules.push(json!({
        "id": "loadResource",
        "title": "播放线路",
        "functionName": "loadResource",
        "type": "stream",
        "cacheDuration": 0,
    }));
    json!({
        "id": "app.vigilrec.live",
        "title": "VigilRec 全平台直播",
        "version": "2.0.0",
        "requiredVersion": "0.0.7",
        "description": "VigilRec 全平台直播间列表、分类与实时观看",
        "author": "VigilRec",
        "contentType": "video",
        "continuousPlay": false,
        "globalParams": [
            {
                "name": "server",
                "title": "服务地址",
                "type": "input",
                "placeholders": [{ "title": "VigilRec 服务地址", "value": base }],
            },
            {
                "name": "token",
                "title": "访问令牌",
                "type": "input",
                "placeholders": [{ "title": "访问令牌", "value": token }],
            },
        ],
        "modules": modules,
        "search": {
            "id": "search",
            "title": "搜索直播间",
            "functionName": "search",
            "params": [
                { "name": "keyword", "title": "关键词", "type": "input" },
                { "name": "page", "title": "页码", "type": "page" },
            ],
        },
    })
}

/// 对外服务根地址：`relay.public_url` 优先，否则从反代请求头推断。
///
/// 反代（Lucky/Nginx/Cloudflare 等）终止 HTTPS 后，要识别：
/// - 协议：`X-Forwarded-Proto` → `Forwarded` → `X-Forwarded-Ssl` → `Front-End-Https`
///   → `X-Url-Scheme` → `Origin`/`Referer` 的 scheme；
/// - 域名：`X-Forwarded-Host` → `Forwarded` → `X-Original-Host` → `Origin`/`Referer`
///   的 host → `Host`。
///
/// `Origin`/`Referer` 兜底很关键：不少反代只改写 `Host` 成上游内网地址、又不补
/// `X-Forwarded-*`，而浏览器发的请求自带外部页面的 Origin/Referer；Rex 直接拉
/// `rex.js` 没有这两个头，此时用 `relay.public_url` 显式固定。
fn base_url_from_headers(public_url: &str, headers: &HeaderMap) -> String {
    let pinned = public_url.trim().trim_end_matches('/');
    if !pinned.is_empty() {
        return pinned.to_string();
    }
    let origin = origin_or_referer_base(headers);
    let proto = forwarded_proto(headers)
        .or_else(|| origin.as_ref().map(|(p, _)| p.clone()))
        .unwrap_or_else(|| "http".to_string());
    let host = forwarded_host(headers)
        .or_else(|| origin.map(|(_, h)| h))
        .or_else(|| header_host(headers, header::HOST.as_str()))
        .unwrap_or_else(|| "127.0.0.1:18080".to_string());
    format!("{proto}://{host}")
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_csv(v: &str) -> &str {
    v.split(',').next().unwrap_or("").trim()
}

fn parse_proto(v: &str) -> Option<String> {
    match first_csv(v).to_ascii_lowercase().as_str() {
        "http" => Some("http".to_string()),
        "https" => Some("https".to_string()),
        _ => None,
    }
}

fn valid_host(raw: &str) -> Option<String> {
    let h = raw.trim().trim_matches('"');
    if h.is_empty()
        || h.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        })
    {
        return None;
    }
    Some(h.to_string())
}

fn header_host(headers: &HeaderMap, name: &str) -> Option<String> {
    header_str(headers, name).and_then(|v| valid_host(first_csv(v)))
}

/// 解析 `Forwarded: for=...;proto=https;host=example.com` 的第一段。
fn forwarded_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    let Some(v) = header_str(headers, "forwarded") else {
        return Vec::new();
    };
    first_csv(v)
        .split(';')
        .filter_map(|part| {
            let (k, val) = part.split_once('=')?;
            Some((
                k.trim().to_ascii_lowercase(),
                val.trim().trim_matches('"').to_string(),
            ))
        })
        .collect()
}

fn forwarded_proto(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = header_str(headers, "x-forwarded-proto").and_then(parse_proto) {
        return Some(v);
    }
    if let Some((_, v)) = forwarded_pairs(headers)
        .into_iter()
        .find(|(k, _)| k == "proto")
    {
        if let Some(p) = parse_proto(&v) {
            return Some(p);
        }
    }
    for name in ["x-forwarded-ssl", "front-end-https"] {
        if let Some(v) = header_str(headers, name) {
            if matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "1" | "true") {
                return Some("https".to_string());
            }
        }
    }
    if let Some(v) = header_str(headers, "x-url-scheme").and_then(parse_proto) {
        return Some(v);
    }
    None
}

fn forwarded_host(headers: &HeaderMap) -> Option<String> {
    if let Some(h) = header_host(headers, "x-forwarded-host") {
        return Some(h);
    }
    if let Some((_, v)) = forwarded_pairs(headers)
        .into_iter()
        .find(|(k, _)| k == "host")
    {
        if let Some(h) = valid_host(&v) {
            return Some(h);
        }
    }
    header_host(headers, "x-original-host")
}

/// 从 `Origin`/`Referer` 取外部协议与域名（浏览器页面地址）。
fn origin_or_referer_base(headers: &HeaderMap) -> Option<(String, String)> {
    for name in ["origin", "referer"] {
        let Some(raw) = header_str(headers, name) else {
            continue;
        };
        let lower = raw.to_ascii_lowercase();
        let (proto, rest) = if lower.starts_with("https://") {
            ("https", raw.get(8..)?)
        } else if lower.starts_with("http://") {
            ("http", raw.get(7..)?)
        } else {
            continue;
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if let Some(h) = valid_host(host) {
            return Some((proto.to_string(), h));
        }
    }
    None
}

/// 把元数据、平台目录、服务地址与令牌嵌进 Rex 模块模板。
fn render_rex_module(meta: &Value, catalog: &[Value], base: &str, token: &str) -> String {
    let meta_js = serde_json::to_string(meta).unwrap_or_else(|_| "{}".to_string());
    let catalog_js = serde_json::to_string(catalog).unwrap_or_else(|_| "[]".to_string());
    let base_js = serde_json::to_string(base).unwrap_or_else(|_| "\"\"".to_string());
    let token_js = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
    REX_MODULE_TEMPLATE
        .replace("__VIGILREC_META__", &meta_js)
        .replace("__VIGILREC_CATALOG__", &catalog_js)
        .replace("__VIGILREC_BASE__", &base_js)
        .replace("__VIGILREC_TOKEN__", &token_js)
}

const REX_MODULE_TEMPLATE: &str = r##"var WidgetMetadata = __VIGILREC_META__;
var VIGILREC_CATALOG = __VIGILREC_CATALOG__;
var VIGILREC_SERVER = __VIGILREC_BASE__;
var VIGILREC_TOKEN = __VIGILREC_TOKEN__;

function vrCleanBase(raw) {
  var s = String(raw == null ? "" : raw).trim();
  if (!s) s = VIGILREC_SERVER;
  while (s.length > 1 && s.charAt(s.length - 1) === "/") s = s.slice(0, -1);
  return s;
}

function vrCfg(params) {
  var server = params && params.server ? params.server : Widget.storage.get("vigilrec.server");
  var token = params && params.token != null && String(params.token).trim() !== ""
    ? params.token
    : Widget.storage.get("vigilrec.token");
  return {
    server: vrCleanBase(server),
    token: String(token == null ? "" : token).trim() || VIGILREC_TOKEN
  };
}

function vrRemember(cfg) {
  try {
    Widget.storage.set("vigilrec.server", cfg.server);
    Widget.storage.set("vigilrec.token", cfg.token);
  } catch (e) {
    console.log("[vigilrec] 保存配置失败", e);
  }
}

function vrWithToken(cfg, path) {
  if (!cfg.token) return cfg.server + path;
  var sep = path.indexOf("?") >= 0 ? "&" : "?";
  return cfg.server + path + sep + "token=" + encodeURIComponent(cfg.token);
}

async function vrGet(cfg, path) {
  var headers = {};
  if (cfg.token) headers["X-Auth-Token"] = cfg.token;
  // JSON 接口用请求头带令牌：candidates/add-options 会把未知 query 当非法筛选值拒绝。
  var r = await Widget.http.get(cfg.server + path, { headers: headers });
  return r && r.data ? r.data : null;
}

function vrFindPlatform(pid) {
  for (var i = 0; i < VIGILREC_CATALOG.length; i++) {
    if (String(VIGILREC_CATALOG[i].id) === String(pid)) return VIGILREC_CATALOG[i];
  }
  return null;
}

function vrCoverUrl(cfg, platform, cover) {
  if (!cover) return "";
  var path = "/api/cover?u=" + encodeURIComponent(cover) + "&p=" + encodeURIComponent(platform);
  return vrWithToken(cfg, path);
}

function vrFormatViewers(n) {
  var v = Number(n) || 0;
  if (v >= 10000) return (Math.round(v / 1000) / 10) + "万";
  return String(v);
}

function vrBuildQuery(pcfg, params, limit, offset, keyword) {
  var parts = ["limit=" + encodeURIComponent(String(limit)), "offset=" + encodeURIComponent(String(offset))];
  var selectors = (pcfg && pcfg.selectors) || [];
  for (var i = 0; i < selectors.length; i++) {
    var sel = selectors[i];
    var val = params && params[sel.param] != null ? String(params[sel.param]) : String(sel.default || "");
    if (!val || val === "__all__") continue;
    parts.push(encodeURIComponent(sel.key) + "=" + encodeURIComponent(val));
  }
  if (keyword) parts.push("q=" + encodeURIComponent(keyword));
  return parts.join("&");
}

function vrLinkFor(platform, room) {
  var pcfg = vrFindPlatform(platform);
  var payload = {
    p: String(platform),
    pn: pcfg ? String(pcfg.name) : String(platform),
    u: String(room.url || ""),
    n: String(room.name || room.title || room.key || ""),
    t: String(room.title || ""),
    c: room.cover ? String(room.cover) : "",
    v: Number(room.viewers) || 0
  };
  return "vg:" + encodeURIComponent(JSON.stringify(payload));
}

function vrParseLink(raw) {
  var s = String(raw == null ? "" : raw);
  if (s.indexOf("vg:") !== 0) return null;
  try {
    var payload = JSON.parse(decodeURIComponent(s.slice(3)));
    if (!payload || typeof payload !== "object") return null;
    var p = typeof payload.p === "string" ? payload.p.trim() : "";
    var u = typeof payload.u === "string" ? payload.u.trim() : "";
    if (!p || !u) return null;
    return {
      p: p,
      pn: typeof payload.pn === "string" ? payload.pn : p,
      u: u,
      n: typeof payload.n === "string" ? payload.n : "",
      t: typeof payload.t === "string" ? payload.t : "",
      c: typeof payload.c === "string" ? payload.c : "",
      v: Number(payload.v) || 0
    };
  } catch (e) {
    return null;
  }
}

function vrToItem(cfg, platform, room) {
  var pcfg = vrFindPlatform(platform);
  var pname = pcfg ? pcfg.name : platform;
  var name = room.name || room.title || room.key || room.url;
  var badges = [];
  if (Array.isArray(room.badges)) {
    for (var i = 0; i < room.badges.length; i++) {
      if (room.badges[i] && room.badges[i].label) badges.push(room.badges[i].label);
    }
  }
  var sub = room.online === false ? "离线" : "直播中";
  if (room.viewers > 0) sub += " · " + vrFormatViewers(room.viewers);
  if (badges.length) sub += " · " + badges.join(" / ");
  var item = {
    id: vrLinkFor(platform, room),
    type: "url",
    link: vrLinkFor(platform, room),
    title: name,
    subtitle: sub,
    description: (room.title && room.title !== name ? room.title + " · " : "") + pname,
    genreTitle: pname
  };
  var cover = vrCoverUrl(cfg, platform, room.cover);
  if (cover) item.coverUrl = cover;
  return item;
}

function vrLiveUrl(cfg, platform, roomUrl) {
  return vrWithToken(
    cfg,
    "/live?platform=" + encodeURIComponent(platform) + "&url=" + encodeURIComponent(roomUrl)
  );
}

async function loadPlatformList(params) {
  var cfg = vrCfg(params);
  vrRemember(cfg);
  var platform = String((params && params.platform) || "").trim();
  var pcfg = vrFindPlatform(platform);
  if (!pcfg) throw new Error("未知平台：" + platform);
  var page = Math.max(1, Number((params && params.page) || 1));
  var limit = 60;
  var offset = (page - 1) * limit;
  var qs = vrBuildQuery(pcfg, params || {}, limit, offset, "");
  var aggParam = pcfg.aggregate;
  var aggValue = aggParam && params && params[aggParam] != null ? String(params[aggParam]) : (aggParam ? String(params && params[aggParam] || "") : "");
  if (aggParam && (aggValue === "__all__" || aggValue === "")) {
    var sel = pcfg.selectors && pcfg.selectors.length ? pcfg.selectors[0] : null;
    var cats = [];
    if (sel && Array.isArray(sel.options)) {
      for (var ci = 0; ci < sel.options.length && cats.length < 10; ci++) {
        var cv = String(sel.options[ci].value || "");
        if (cv && cv !== "__all__") cats.push(cv);
      }
    }
    if (!cats.length) throw new Error("平台没有可用分类：" + platform);
    var jobs = cats.map(function (cat) {
      var p2 = {};
      for (var k in (params || {})) p2[k] = params[k];
      p2[aggParam] = cat;
      var qs2 = vrBuildQuery(pcfg, p2, 20, (page - 1) * 20, "");
      return vrGet(cfg, "/api/platforms/" + encodeURIComponent(platform) + "/candidates?" + qs2)
        .then(function (d) { return (d && Array.isArray(d.items)) ? d.items : []; })
        .catch(function () { return []; });
    });
    var merged = [];
    var groups = await Promise.all(jobs);
    var seen = {};
    for (var gi = 0; gi < groups.length; gi++) {
      for (var ri = 0; ri < groups[gi].length; ri++) {
        var room = groups[gi][ri];
        var key = String(room.url || room.key || room.name);
        if (seen[key]) continue;
        seen[key] = true;
        merged.push(room);
      }
    }
    merged.sort(function (a, b) { return (Number(b.viewers) || 0) - (Number(a.viewers) || 0); });
    return merged.slice(0, limit).map(function (room) { return vrToItem(cfg, platform, room); });
  }
  var data = await vrGet(cfg, "/api/platforms/" + encodeURIComponent(platform) + "/candidates?" + qs);
  if (!data || !Array.isArray(data.items)) throw new Error("平台列表返回异常");
  return data.items.map(function (room) { return vrToItem(cfg, platform, room); });
}

async function loadDetail(link) {
  var v = vrParseLink(link);
  if (!v) return null;
  var cfg = vrCfg({});
  var stream = vrLiveUrl(cfg, v.p, v.u);
  var title = v.n || v.t || v.u;
  var item = {
    id: link,
    type: "url",
    link: link,
    title: title,
    subtitle: "直播中",
    description: (v.t && v.t !== title ? v.t + " · " : "") + (v.pn || v.p),
    videoUrl: stream,
    playerType: "app",
    customHeaders: { "X-Forward-Skip-Redirect-Probe": "1" }
  };
  var cover = vrCoverUrl(cfg, v.p, v.c);
  if (cover) item.coverUrl = cover;
  item.episodeItems = [
    {
      id: link + ":live",
      type: "url",
      link: link,
      title: title,
      episode: 1,
      videoUrl: stream,
      playerType: "app",
      customHeaders: { "X-Forward-Skip-Redirect-Probe": "1" }
    }
  ];
  return item;
}

async function loadResource(params) {
  var raw = params && params.link ? params.link : (params && params.id ? params.id : "");
  var v = vrParseLink(raw);
  if (!v) return [];
  var cfg = vrCfg(params);
  var stream = vrLiveUrl(cfg, v.p, v.u);
  return [
    {
      name: "直播线路 · " + v.p,
      url: stream,
      description: "HTTP-FLV 实时流",
      playerType: "app",
      customHeaders: { "X-Forward-Skip-Redirect-Probe": "1" }
    }
  ];
}

async function search(params) {
  var cfg = vrCfg(params || {});
  vrRemember(cfg);
  var keyword = String((params && params.keyword) || "").trim();
  if (!keyword) return [];
  var page = Math.max(1, Number((params && params.page) || 1));
  var limit = 24;
  var offset = (page - 1) * limit;
  var jobs = [];
  for (var i = 0; i < VIGILREC_CATALOG.length; i++) {
    var pcfg = VIGILREC_CATALOG[i];
    if (!pcfg.search) continue;
    jobs.push((function (pc) {
      var qs = vrBuildQuery(pc, {}, limit, offset, keyword);
      return vrGet(cfg, "/api/platforms/" + encodeURIComponent(pc.id) + "/candidates?" + qs)
        .then(function (data) {
          var items = (data && Array.isArray(data.items)) ? data.items : [];
          return items.map(function (room) { return vrToItem(cfg, pc.id, room); });
        })
        .catch(function (e) {
          console.log("[vigilrec] 搜索平台失败 " + pc.id, e);
          return [];
        });
    })(pcfg));
  }
  var groups = await Promise.all(jobs);
  var seen = {};
  var out = [];
  for (var g = 0; g < groups.length; g++) {
    for (var j = 0; j < groups[g].length; j++) {
      var it = groups[g][j];
      if (!seen[it.id]) {
        seen[it.id] = true;
        out.push(it);
      }
    }
  }
  return out;
}
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_prefers_forwarded_proto_and_host() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("192.168.1.9:18080"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "http://192.168.1.9:18080"
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://192.168.1.9:18080"
        );
        headers.insert(
            "x-forwarded-host",
            axum::http::HeaderValue::from_static("vigil.example.com"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://vigil.example.com"
        );
    }

    #[test]
    fn base_url_uses_public_url_verbatim() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("127.0.0.1:18080"),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("http"),
        );
        assert_eq!(
            base_url_from_headers("https://vigil.example.com/", &headers),
            "https://vigil.example.com",
            "配置的对外地址优先，忽略请求头"
        );
    }

    #[test]
    fn base_url_falls_back_to_origin_and_referer_behind_proxy() {
        // 反代把 Host 改写成上游内网地址、又不补 X-Forwarded-*：浏览器请求自带
        // 外部页面地址，靠 Origin/Referer 还原真实外网地址与协议。
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("192.168.2.38:18080"),
        );
        headers.insert(
            header::REFERER,
            axum::http::HeaderValue::from_static("https://vigil.example.com/settings/relay"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://vigil.example.com"
        );
        headers.insert(
            header::ORIGIN,
            axum::http::HeaderValue::from_static("https://other.example.com:8443"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://other.example.com:8443"
        );
    }

    #[test]
    fn base_url_understands_forwarded_header_and_ssl_flags() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("internal:18080"),
        );
        headers.insert(
            "forwarded",
            axum::http::HeaderValue::from_static("for=1.2.3.4;proto=https;host=vigil.example.com"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://vigil.example.com"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("vigil.example.com"),
        );
        headers.insert(
            "x-forwarded-ssl",
            axum::http::HeaderValue::from_static("on"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "https://vigil.example.com"
        );
        // 非法协议被忽略，不把脏字符拼进 JS。
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_static("vigil.example.com"),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("javascript"),
        );
        assert_eq!(
            base_url_from_headers("", &headers),
            "http://vigil.example.com"
        );
    }

    #[test]
    fn rex_module_embeds_metadata_catalog_base_and_token() {
        let catalog = vec![json!({
            "id": "stripchat",
            "name": "Stripchat",
            "search": true,
            "selectors": [{ "key": "tab", "label": "分类", "param": "s_tab", "default": "girls",
                "options": [{ "value": "girls", "title": "女主播" }] }]
        })];
        let meta = build_metadata(&catalog, "http://10.0.0.2:18080", "a\"b");
        let js = render_rex_module(&meta, &catalog, "http://10.0.0.2:18080", "a\"b");
        assert!(js.starts_with("var WidgetMetadata = "));
        assert!(js.contains("var VIGILREC_SERVER = \"http://10.0.0.2:18080\";"));
        assert!(js.contains("var VIGILREC_TOKEN = \"a\\\"b\";"));
        assert!(js.contains("\"id\":\"platform_stripchat\""));
        assert!(js.contains("\"id\":\"loadResource\""));
        assert!(js.contains("function loadPlatformList"));
        assert!(js.contains("/live?platform="));
    }
}
