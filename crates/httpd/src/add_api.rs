//! 统一添加模型 HTTP 框架。
//!
//! 三条统一端点（前端只认这套契约，不再按平台名分支）：
//! - `GET /api/platforms/{id}/add-model`：平台添加模型（筛选维度 / 分页 / 搜索声明）
//! - `GET /api/platforms/{id}/add-options?source=&parent=`：动态选项源（聚合子平台 / SOOP 分类树）
//! - `GET /api/platforms/{id}/candidates?<selectors>&q=&limit=&offset=`：统一候选列表
//!
//! 平台差异全部在 `vigilrec_sources::add_model`（声明）与
//! `vigilrec_sources::platform_ops`（分发/归一化）；本文件只做 HTTP 校验与转发。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;

use vigilrec_sources::add_model::{
    add_model_for, AddOptionsReply, CandidateQuery, CandidateSpec, SelectorKind, SelectorOptions,
};

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

/// 统一候选查询里不参与 selector 解析的保留参数。
///
/// `token` 也是保留参数：鉴权中间件允许 `?token=` 只读访问（Rex/播放器用），
/// 不能把它当成未知筛选值 400。
const RESERVED_QUERY: &[&str] = &["q", "limit", "offset", "refresh", "token"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/platforms/{id}/add-model", get(get_add_model))
        .route("/api/platforms/{id}/add-options", get(get_add_options))
        .route("/api/platforms/{id}/candidates", get(list_candidates))
}

fn unknown_platform(id: &str) -> ApiError {
    ApiError::bad_request(codes::ROOM_UNKNOWN_PLATFORM, format!("未知平台：{id}"))
}

async fn get_add_model(Path(id): Path<String>) -> ApiResult<Json<vigilrec_sources::AddModel>> {
    add_model_for(&id)
        .map(Json)
        .ok_or_else(|| unknown_platform(&id))
}

#[derive(Debug, Deserialize)]
pub struct OptionsQuery {
    pub source: String,
    /// 级联第二级：只返回该父项下的子项；空则返回全部（含顶层分组项）。
    pub parent: Option<String>,
}

async fn get_add_options(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<OptionsQuery>,
) -> ApiResult<Json<AddOptionsReply>> {
    let platform = id.trim().to_ascii_lowercase();
    let model = add_model_for(&platform).ok_or_else(|| unknown_platform(&platform))?;
    let source = q.source.trim().to_string();
    let declared = model
        .candidate
        .as_ref()
        .map(|c| {
            c.selectors.iter().any(|s| {
                matches!(&s.options, SelectorOptions::Dynamic { source: s_name } if *s_name == source)
            })
        })
        .unwrap_or(false);
    if !declared {
        return Err(ApiError::bad_request(
            "add.unknown_source",
            format!("平台 {platform} 未声明动态选项源：{source}"),
        ));
    }

    let mut options = st.platform.platform_options(&platform, &source).await?;
    if let Some(parent) = q.parent.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        options.retain(|o| o.parent.as_deref() == Some(parent));
    }
    Ok(Json(AddOptionsReply { options }))
}

async fn list_candidates(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(raw): Query<HashMap<String, String>>,
) -> ApiResult<Json<vigilrec_sources::add_model::CandidatePage>> {
    let platform = id.trim().to_ascii_lowercase();
    let model = add_model_for(&platform).ok_or_else(|| unknown_platform(&platform))?;

    let q = raw
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let limit = parse_u32(raw.get("limit")).unwrap_or(60).clamp(1, 120);
    let offset = parse_u32(raw.get("offset")).unwrap_or(0);

    let selectors = match &model.candidate {
        Some(spec) => resolve_selectors(spec, &raw)?,
        None => {
            // 无列表能力平台：只允许 q/limit/offset，走解析候选路径。
            if !model.search.resolve_only {
                return Err(ApiError::bad_request(
                    "add.no_candidates",
                    format!("平台 {platform} 不接受候选查询"),
                ));
            }
            for key in raw.keys() {
                if !RESERVED_QUERY.contains(&key.as_str()) {
                    return Err(ApiError::bad_request(
                        "add.unknown_query",
                        format!("未知查询参数：{key}"),
                    ));
                }
            }
            if q.is_empty() {
                return Err(ApiError::bad_request(
                    "add.empty_query",
                    "请输入主播 ID 或房间链接",
                ));
            }
            BTreeMap::new()
        }
    };

    let page = st
        .platform
        .platform_candidates(
            &platform,
            CandidateQuery {
                selectors,
                q,
                limit,
                offset,
            },
        )
        .await?;
    // 边浏览边把「主播名 → 封面」写进名字索引（多彩按名复用靠它）。
    if st.covers.capture_candidates(&page.items) > 0 {
        if let Err(e) = st.covers.persist_name_index(&st.state_dir) {
            tracing::warn!(error = %e, "封面名字索引落盘失败");
        }
    }
    Ok(Json(page))
}

fn parse_u32(v: Option<&String>) -> Option<u32> {
    v.and_then(|s| s.trim().parse::<u32>().ok())
}

/// 校验并归一化 selector 参数：未知参数 / 非法值直接 400，不静默降级。
fn resolve_selectors(
    spec: &CandidateSpec,
    raw: &HashMap<String, String>,
) -> ApiResult<BTreeMap<String, String>> {
    let allowed: Vec<&str> = spec.selectors.iter().map(|s| s.key.as_str()).collect();
    for key in raw.keys() {
        if RESERVED_QUERY.contains(&key.as_str()) {
            continue;
        }
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_request(
                "add.unknown_query",
                format!("未知查询参数：{key}"),
            ));
        }
    }

    let mut out = BTreeMap::new();
    for sel in &spec.selectors {
        let picked = raw
            .get(&sel.key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| sel.default.clone());
        if picked.is_empty() {
            if sel.required {
                return Err(ApiError::bad_request(
                    "add.missing_selector",
                    format!("缺少必选筛选条件：{}", sel.label),
                ));
            }
            continue;
        }
        if let SelectorOptions::Static { options } = &sel.options {
            let valid = match sel.kind {
                SelectorKind::Cascade => options
                    .iter()
                    .any(|o| o.value == picked && o.parent.is_some()),
                _ => options.iter().any(|o| o.value == picked),
            };
            if !valid {
                return Err(ApiError::bad_request(
                    "add.bad_selector",
                    format!("非法筛选值：{}={picked}", sel.key),
                ));
            }
        }
        out.insert(sel.key.clone(), picked);
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn router_registers_unified_add_routes() {
        let src = include_str!("add_api.rs");
        assert!(src.contains("/api/platforms/{id}/add-model"));
        assert!(src.contains("/api/platforms/{id}/add-options"));
        assert!(src.contains("/api/platforms/{id}/candidates"));
    }

    #[test]
    fn resolve_selectors_uses_defaults_and_validates() {
        let spec = add_model_for("pandatv").unwrap().candidate.unwrap();
        let raw = HashMap::new();
        let sel = resolve_selectors(&spec, &raw).unwrap();
        assert_eq!(sel.get("tab").map(String::as_str), Some("all"));
        assert_eq!(sel.get("adult").map(String::as_str), Some("all"));
        assert!(!sel.contains_key("sort"), "sort 默认空串应视为未选择");

        let mut raw = HashMap::new();
        raw.insert("tab".to_string(), "realtime".to_string());
        raw.insert("sort".to_string(), "viewcount".to_string());
        raw.insert("adult".to_string(), "adult".to_string());
        let sel = resolve_selectors(&spec, &raw).unwrap();
        assert_eq!(sel.get("sort").map(String::as_str), Some("viewcount"));

        let mut bad = HashMap::new();
        bad.insert("tab".to_string(), "nope".to_string());
        assert!(resolve_selectors(&spec, &bad).is_err());

        let mut unknown = HashMap::new();
        unknown.insert("whatever".to_string(), "1".to_string());
        assert!(resolve_selectors(&spec, &unknown).is_err());
    }

    #[test]
    fn resolve_selectors_requires_dynamic_selector_and_keeps_bigo_default() {
        let agg = add_model_for("baoyu").unwrap().candidate.unwrap();
        assert!(resolve_selectors(&agg, &HashMap::new()).is_err());
        let mut ok = HashMap::new();
        ok.insert("sub".to_string(), "449".to_string());
        assert_eq!(
            resolve_selectors(&agg, &ok)
                .unwrap()
                .get("sub")
                .map(String::as_str),
            Some("449")
        );

        // BIGO 地区已改为动态源 `bigo_regions`：缺省仍回落 ALL，显式叶子原样透传。
        let bigo = add_model_for("bigo").unwrap().candidate.unwrap();
        assert_eq!(
            resolve_selectors(&bigo, &HashMap::new())
                .unwrap()
                .get("tab")
                .map(String::as_str),
            Some("ALL")
        );
        let mut leaf = HashMap::new();
        leaf.insert("tab".to_string(), "IN".to_string());
        assert_eq!(
            resolve_selectors(&bigo, &leaf)
                .unwrap()
                .get("tab")
                .map(String::as_str),
            Some("IN")
        );
    }
}
