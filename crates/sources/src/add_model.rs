//! 统一添加模型：声明层（契约类型 + 各平台 `AddModel`）。
//!
//! 添加房间只有一套前端流程：两种添加方式都由声明驱动，前端不按平台名分支：
//! - [`AddModel::search`]：方式一「文本框搜索添加」——输入主播 ID/名字（单行），
//!   在对应平台搜索后进入候选确认页；**所有平台都开启**。没有在线列表能力的
//!   平台（douyin/generic）标记 `resolve_only=true`，由后端把输入逐条解析成
//!   候选（探测归一化），前端流程不变。
//! - [`AddModel::candidate`]：方式二「列表浏览添加」——具备在线列表能力的平台
//!   额外提供全量列表，筛选维度用有序的 [`SelectorSpec`] 描述，固定按
//!   **分级（正常/成人）→ 分类（平台房间类别）→ 地区 → 排序（仅排序不过滤）**
//!   排列；聚合子平台 / 动态分类树按平台实际能力出现，两种方式共用同一组筛选。
//!
//! 声明与 [`crate::capability::builtin_matrix`] 是派生关系：`room_list` 决定
//! 是否有列表候选源，`candidate_search` 决定搜索口径，`room_tabs` 里 `order:`
//! 前缀项拆成独立排序维度。模块底部守卫测试锁住两者一致。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::capability::{builtin_matrix, PlatformCapability};

/// 单个平台的统一添加模型。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AddModel {
    pub platform: String,
    /// 方式一：文本框搜索添加（全平台都开启，单行输入）。
    pub search: SearchSpec,
    /// 方式二：列表浏览；没有在线列表能力的平台为 `None`。
    pub candidate: Option<CandidateSpec>,
}

/// 方式一（文本框搜索添加）声明。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SearchSpec {
    pub enabled: bool,
    /// 一次只加一行，不支持多行输入。
    pub single_line: bool,
    pub hint: String,
    /// 平台没有在线列表/搜索接口：后端把输入解析/探测成候选卡片。
    pub resolve_only: bool,
}

/// 候选挑选声明。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CandidateSpec {
    /// 是否支持服务端关键字搜索（前端不再本地过滤）。
    pub search: bool,
    /// 分页形态：`offset` 分页或全量一次返回。
    pub paging: PagingMode,
    /// 是否存在运行期动态选项源（需调 `add-options`）。
    pub dynamic_options: bool,
    /// 有序筛选维度，前端按序渲染。
    pub selectors: Vec<SelectorSpec>,
}

/// 分页形态。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PagingMode {
    /// 按 `limit` / `offset` 分页；响应 `next_offset` 由后端算好。
    Offset,
    /// 一次返回全量。
    None,
}

/// 单个筛选维度的声明。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SelectorSpec {
    /// 查询参数键（统一候选接口用它做 query key）。
    pub key: String,
    pub label: String,
    /// 级联第一级（父项）的标签；非级联为空。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_label: Option<String>,
    pub kind: SelectorKind,
    pub options: SelectorOptions,
    /// 缺省值；`required=true` 时不能为空串。
    pub default: String,
    pub required: bool,
    /// 维度语义说明（如排序「仅按规则排序，不过滤房间」）；非空时前端展示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// 筛选控件形态。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SelectorKind {
    /// 单级下拉。
    Select,
    /// 两级级联（父项 value 形如 `group:xx` / `theme:xx`，子项 value 即请求值）。
    Cascade,
    /// 三态（全部 / 正常房间 / 成人房间）。
    TriState,
}

/// 选项来源：内联静态列表，或运行期动态源。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SelectorOptions {
    Static { options: Vec<SelectorOption> },
    Dynamic { source: String },
}

/// 一个可选项。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SelectorOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// 级联时所属上级 value；顶层为空。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// 统一候选查询。
#[derive(Debug, Clone, Default)]
pub struct CandidateQuery {
    /// 命中 [`SelectorSpec::key`] 的取值（已去掉空值，由后端填好缺省）。
    pub selectors: BTreeMap<String, String>,
    pub q: String,
    pub limit: u32,
    pub offset: u32,
}

impl CandidateQuery {
    pub fn selector(&self, key: &str) -> Option<&str> {
        self.selectors.get(key).map(String::as_str)
    }
}

/// 统一候选响应。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CandidatePage {
    pub items: Vec<CandidateRoom>,
    pub total: u64,
    /// 下一页偏移；`None` 表示没有下一页。
    pub next_offset: Option<u32>,
    pub has_more: bool,
}

/// 统一候选卡片（替代各平台私有 DTO）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CandidateRoom {
    /// 平台内唯一键（选择态用）。
    pub key: String,
    pub platform: String,
    /// 已归一化、可直接建房间的 URL。
    pub url: String,
    pub name: String,
    pub title: String,
    pub cover: Option<String>,
    pub online: bool,
    pub viewers: u64,
    pub adult: bool,
    pub promoted: bool,
    /// 通用角标（房间类型 / 付费 / PK 等平台附加信息）。
    pub badges: Vec<CandidateBadge>,
}

/// 通用角标。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CandidateBadge {
    /// 角标类别：`room_type` / `paid` / `pk` 等。
    pub kind: String,
    pub label: String,
    /// 配色档：`amber` / `sky` / `violet` / `rose` / `muted`。
    pub tone: String,
}

/// 动态选项响应。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AddOptionsReply {
    pub options: Vec<SelectorOption>,
}

/// 所有已知平台的动态选项源名（声明层白名单）。
pub const DYNAMIC_SOURCES: &[&str] = &[
    "soop_categories",
    "bigo_regions",
    "baoyu_sub_platforms",
    "duocai_sub_platforms",
];

/// SOOP 成人叶子分类号（服务端分类树里出现，前端单列）。
pub const SOOP_ADULT_CATE: &str = "00300000";
/// SOOP 动态分类树的成人顶级项 value。
pub const SOOP_ADULT_THEME: &str = "theme:__adult__";

const SEARCH_HINT: &str = "输入主播 ID 或主播名字";

/// 取某平台的添加模型；未知平台返回 `None`。
pub fn add_model_for(platform: &str) -> Option<AddModel> {
    let platform = platform.trim().to_ascii_lowercase();
    let cap = builtin_matrix().into_iter().find(|c| c.id == platform)?;
    Some(build_add_model(&cap))
}

/// 全量添加模型（按能力矩阵顺序）。
pub fn all_add_models() -> Vec<AddModel> {
    builtin_matrix().iter().map(build_add_model).collect()
}

fn build_add_model(cap: &PlatformCapability) -> AddModel {
    AddModel {
        platform: cap.id.clone(),
        search: SearchSpec {
            enabled: true,
            single_line: true,
            hint: SEARCH_HINT.to_string(),
            resolve_only: !cap.capabilities.candidate_search,
        },
        candidate: cap.capabilities.room_list.then(|| build_candidate(cap)),
    }
}

fn build_candidate(cap: &PlatformCapability) -> CandidateSpec {
    let mut selectors: Vec<SelectorSpec> = Vec::new();
    let mut paging = PagingMode::None;

    match cap.id.as_str() {
        "baoyu" | "duocai" => {
            let source = if cap.id == "baoyu" {
                "baoyu_sub_platforms"
            } else {
                "duocai_sub_platforms"
            };
            selectors.push(SelectorSpec {
                key: "sub".into(),
                // 鲍鱼才是聚合平台（子平台）；多彩这里是频道分类，不叫子平台。
                label: if cap.id == "baoyu" {
                    "子平台"
                } else {
                    "频道"
                }
                .into(),
                group_label: None,
                kind: SelectorKind::Select,
                options: SelectorOptions::Dynamic {
                    source: source.to_string(),
                },
                default: String::new(),
                required: true,
                hint: None,
            });
        }
        "fc2" => {
            // FC2 两个分区（成人区 / 普通区）是「分级」而非房间类别：
            // 值仍沿用 `tab` 的 all/adult 以对齐适配器分区参数。
            selectors.push(SelectorSpec {
                key: "tab".into(),
                label: "分级".into(),
                group_label: None,
                kind: SelectorKind::Select,
                options: SelectorOptions::Static {
                    options: vec![
                        SelectorOption {
                            value: "all".into(),
                            label: "正常房间".into(),
                            hint: None,
                            parent: None,
                        },
                        SelectorOption {
                            value: "adult".into(),
                            label: "成人房间".into(),
                            hint: None,
                            parent: None,
                        },
                    ],
                },
                default: "all".into(),
                required: false,
                hint: None,
            });
        }
        "bigo" => {
            // 官网 `/OInterface/getRegionList` 动态下发「大洲 → 地区」两级；
            // 不再把 91 个地区写死在 add-model 里。
            selectors.push(dynamic_cascade(
                "tab",
                "地区",
                Some("大洲"),
                "bigo_regions",
                true,
                "ALL",
            ));
        }
        "soop" => {
            selectors.push(dynamic_cascade(
                "tab",
                "子分类",
                Some("大分类"),
                "soop_categories",
                true,
                "",
            ));
            selectors.extend(build_tab_selectors(cap, true));
        }
        _ => {
            // 分级在分类之前：先区分正常/成人房间，再按平台房间类别筛选。
            if cap.id == "pandatv" {
                selectors.push(adult_selector());
            }
            selectors.extend(build_tab_selectors(cap, false));
            if !cap.room_regions.is_empty() {
                let options: Vec<SelectorOption> = cap
                    .room_regions
                    .iter()
                    .map(|r| SelectorOption {
                        value: r.value.clone(),
                        label: r.label.clone(),
                        hint: None,
                        parent: None,
                    })
                    .collect();
                let default = cap
                    .room_regions
                    .first()
                    .map(|r| r.value.clone())
                    .unwrap_or_default();
                selectors.push(SelectorSpec {
                    key: "region".into(),
                    label: "地区".into(),
                    group_label: None,
                    kind: SelectorKind::Select,
                    options: SelectorOptions::Static { options },
                    default,
                    required: false,
                    hint: None,
                });
            }
        }
    }

    // 统一维度顺序：分级 → 分类 → 地区 → 排序（仅排序，不过滤房间）。
    selectors.sort_by_key(|s| selector_rank(&s.key));

    if matches!(
        cap.id.as_str(),
        "stripchat" | "fc2" | "chaturbate" | "cam4" | "camsoda" | "amateurtv" | "pandatv" | "soop"
    ) {
        paging = PagingMode::Offset;
    }

    let dynamic_options = selectors
        .iter()
        .any(|s| matches!(s.options, SelectorOptions::Dynamic { .. }));

    CandidateSpec {
        search: cap.capabilities.candidate_search,
        paging,
        dynamic_options,
        selectors,
    }
}

/// 筛选维度展示顺序：分级（adult/sub）→ 分类（tab）→ 地区（region）→ 排序（sort）。
fn selector_rank(key: &str) -> u8 {
    match key {
        "adult" | "sub" => 0,
        "tab" => 1,
        "region" => 2,
        "sort" => 9,
        _ => 5,
    }
}

/// 从能力矩阵的 `room_tabs` 派生筛选/排序维度。
///
/// - 普通项（无 `order:` 前缀）合成 `tab` 单级下拉；
/// - `order:` 前缀项拆成独立 `sort` 下拉（首项为空串「默认」，避免改变缺省排序）。
fn build_tab_selectors(cap: &PlatformCapability, skip_tab: bool) -> Vec<SelectorSpec> {
    let mut out = Vec::new();
    let tabs: Vec<_> = cap
        .room_tabs
        .iter()
        .filter(|t| !t.value.starts_with("order:"))
        .collect();
    let orders: Vec<_> = cap
        .room_tabs
        .iter()
        .filter(|t| t.value.starts_with("order:"))
        .collect();

    if !skip_tab && !tabs.is_empty() {
        let options: Vec<SelectorOption> = tabs
            .iter()
            .map(|t| SelectorOption {
                value: t.value.clone(),
                label: t.label.clone(),
                hint: None,
                parent: None,
            })
            .collect();
        out.push(SelectorSpec {
            key: "tab".into(),
            label: "分类".into(),
            group_label: None,
            kind: SelectorKind::Select,
            options: SelectorOptions::Static { options },
            default: tabs[0].value.clone(),
            required: false,
            hint: None,
        });
    }

    if !orders.is_empty() {
        let mut options = vec![SelectorOption {
            value: String::new(),
            label: "默认".into(),
            hint: None,
            parent: None,
        }];
        for t in orders {
            let value = t.value.trim_start_matches("order:").to_string();
            options.push(SelectorOption {
                value,
                label: t.label.clone(),
                hint: None,
                parent: None,
            });
        }
        out.push(SelectorSpec {
            key: "sort".into(),
            label: "排序".into(),
            group_label: None,
            kind: SelectorKind::Select,
            options: SelectorOptions::Static { options },
            default: String::new(),
            required: false,
            hint: Some("仅按规则排序，不过滤房间".into()),
        });
    }
    out
}

fn dynamic_cascade(
    key: &str,
    label: &str,
    group_label: Option<&str>,
    source: &str,
    required: bool,
    default: &str,
) -> SelectorSpec {
    SelectorSpec {
        key: key.into(),
        label: label.into(),
        group_label: group_label.map(str::to_string),
        kind: SelectorKind::Cascade,
        options: SelectorOptions::Dynamic {
            source: source.into(),
        },
        default: default.into(),
        required,
        hint: None,
    }
}

fn adult_selector() -> SelectorSpec {
    SelectorSpec {
        key: "adult".into(),
        label: "分级".into(),
        group_label: None,
        kind: SelectorKind::TriState,
        options: SelectorOptions::Static {
            options: vec![
                SelectorOption {
                    value: "all".into(),
                    label: "全部".into(),
                    hint: None,
                    parent: None,
                },
                SelectorOption {
                    value: "normal".into(),
                    label: "正常房间".into(),
                    hint: None,
                    parent: None,
                },
                SelectorOption {
                    value: "adult".into(),
                    label: "成人房间".into(),
                    hint: None,
                    parent: None,
                },
            ],
        },
        default: "all".into(),
        required: false,
        hint: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_platform_has_add_model_consistent_with_capability() {
        for cap in builtin_matrix() {
            let m = add_model_for(&cap.id).unwrap_or_else(|| panic!("缺少 AddModel：{}", cap.id));
            assert!(m.search.enabled && m.search.single_line, "{}", cap.id);
            assert_eq!(
                m.search.resolve_only, !cap.capabilities.candidate_search,
                "{}",
                cap.id
            );
            assert_eq!(
                m.candidate.is_some(),
                cap.capabilities.room_list,
                "{}: room_list 与 candidate 不一致",
                cap.id
            );
            if let Some(c) = &m.candidate {
                assert_eq!(c.search, cap.capabilities.candidate_search, "{}", cap.id);
                assert!(!c.selectors.is_empty(), "{} 候选源必须有筛选维度", cap.id);
                let mut keys = std::collections::BTreeSet::new();
                for s in &c.selectors {
                    assert!(
                        keys.insert(s.key.clone()),
                        "{} 重复 selector：{}",
                        cap.id,
                        s.key
                    );
                    if let SelectorOptions::Static { options } = &s.options {
                        for o in options {
                            if s.kind == SelectorKind::Cascade && o.parent.is_none() {
                                continue; // 顶层只做分组展示
                            }
                            assert!(!o.value.is_empty() || !s.required, "{}: {}", cap.id, s.key);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dynamic_sources_are_whitelisted() {
        for m in all_add_models() {
            if let Some(c) = m.candidate {
                for s in c.selectors {
                    if let SelectorOptions::Dynamic { source } = s.options {
                        assert!(
                            DYNAMIC_SOURCES.contains(&source.as_str()),
                            "未登记动态选项源：{source}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn pandatv_splits_filter_and_sort_and_has_adult() {
        let m = add_model_for("pandatv").unwrap();
        let c = m.candidate.unwrap();
        // 顺序固定：先分级 → 分类 → 排序。
        let keys: Vec<&str> = c.selectors.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, vec!["adult", "tab", "sort"]);
        let tab = c.selectors.iter().find(|s| s.key == "tab").unwrap();
        assert_eq!(tab.default, "all");
        let sort = c.selectors.iter().find(|s| s.key == "sort").unwrap();
        assert_eq!(sort.default, "");
        assert!(
            sort.hint.as_deref().is_some_and(|h| h.contains("不过滤")),
            "排序需声明仅排序不过滤"
        );
        let adult = c.selectors.iter().find(|s| s.key == "adult").unwrap();
        assert_eq!(adult.kind, SelectorKind::TriState);
        let SelectorOptions::Static { options } = &adult.options else {
            panic!("adult 应为静态选项");
        };
        let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, vec!["全部", "正常房间", "成人房间"]);
        assert_eq!(c.paging, PagingMode::Offset);
    }

    #[test]
    fn fc2_exposes_grade_as_adult_normal_rooms() {
        let m = add_model_for("fc2").unwrap();
        let c = m.candidate.unwrap();
        let keys: Vec<&str> = c.selectors.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, vec!["tab"]);
        let grade = &c.selectors[0];
        assert_eq!(grade.label, "分级");
        let SelectorOptions::Static { options } = &grade.options else {
            panic!("fc2 分级应为静态选项");
        };
        let pairs: Vec<(&str, &str)> = options
            .iter()
            .map(|o| (o.value.as_str(), o.label.as_str()))
            .collect();
        assert_eq!(pairs, vec![("all", "正常房间"), ("adult", "成人房间")]);
        assert_eq!(grade.default, "all");
    }

    #[test]
    fn selectors_always_ordered_grade_category_region_sort() {
        for m in all_add_models() {
            let Some(c) = m.candidate else { continue };
            let ranks: Vec<u8> = c.selectors.iter().map(|s| selector_rank(&s.key)).collect();
            assert!(
                ranks.windows(2).all(|w| w[0] <= w[1]),
                "{} 筛选维度顺序应为 分级→分类→地区→排序：{:?}",
                m.platform,
                c.selectors.iter().map(|s| &s.key).collect::<Vec<_>>()
            );
            if let Some(sort) = c.selectors.iter().find(|s| s.key == "sort") {
                assert!(
                    sort.hint.as_deref().is_some_and(|h| h.contains("不过滤")),
                    "{} 排序需声明不过滤房间",
                    m.platform
                );
            }
        }
    }

    #[test]
    fn aggregator_and_soop_require_dynamic_selector() {
        for id in ["baoyu", "duocai", "soop"] {
            let m = add_model_for(id).unwrap();
            let c = m.candidate.unwrap();
            assert!(c.dynamic_options, "{id}");
            assert!(c.selectors.iter().any(|s| s.required), "{id}");
        }
        // SOOP 分类是两级级联：大分类 / 子分类分开命名，不再合并成一个「分类」。
        let soop = add_model_for("soop").unwrap().candidate.unwrap();
        let cascade = soop
            .selectors
            .iter()
            .find(|s| s.kind == SelectorKind::Cascade)
            .unwrap();
        assert_eq!(cascade.group_label.as_deref(), Some("大分类"));
        assert_eq!(cascade.label, "子分类");
    }

    #[test]
    fn bigo_cascade_is_dynamic_and_defaults_to_all() {
        let m = add_model_for("bigo").unwrap();
        let c = m.candidate.unwrap();
        let s = c.selectors.iter().find(|s| s.key == "tab").unwrap();
        assert!(matches!(
            &s.options,
            SelectorOptions::Dynamic { source } if source == "bigo_regions"
        ));
        assert_eq!(s.default, "ALL");
        assert_eq!(s.group_label.as_deref(), Some("大洲"));
    }

    #[test]
    fn douyin_and_generic_have_no_candidate() {
        for id in ["douyin", "generic"] {
            let m = add_model_for(id).unwrap();
            assert!(m.candidate.is_none(), "{id}");
            assert!(m.search.enabled && m.search.single_line, "{id}");
            assert!(m.search.resolve_only, "{id}");
        }
    }
}
