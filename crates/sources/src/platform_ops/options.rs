use crate::adapter::AdapterCtx;
use crate::adapters::baoyu::{Baoyu, BaoyuSubPlatform};
use crate::adapters::duocai;
use crate::add_model::{SelectorOption, SOOP_ADULT_CATE, SOOP_ADULT_THEME};
use crate::error::SourceError;

/// 动态选项源（聚合子平台 / SOOP 分类树）。
pub async fn options(
    ctx: &AdapterCtx,
    platform: &str,
    source: &str,
) -> Result<Vec<SelectorOption>, SourceError> {
    match source {
        "soop_categories" => {
            let themes = crate::adapters::soop::Soop::categories(ctx).await?;
            Ok(soop_category_options(&themes))
        }
        "baoyu_sub_platforms" => {
            let _ = platform;
            let list = Baoyu::sub_platforms(ctx).await?;
            Ok(sub_platform_options(&list))
        }
        "duocai_sub_platforms" => {
            let list = duocai::DuoCai::sub_platforms(ctx).await?;
            Ok(sub_platform_options(&list))
        }
        "bigo_regions" => {
            let groups = match crate::adapters::bigo::Bigo::region_groups(ctx).await {
                Ok(g) => g,
                Err(e) => {
                    // 上游地区接口异常时不阻塞添加房间：回落到内置兜底表。
                    tracing::warn!(error = %e, "BIGO 地区动态拉取失败，回落内置地区表");
                    crate::adapters::bigo::bigo_region_fallback_groups()
                }
            };
            Ok(bigo_region_options(&groups))
        }
        other => Err(SourceError::Unsupported(format!(
            "未实现的动态选项源：{other}"
        ))),
    }
}

fn bigo_region_options(groups: &[crate::adapters::bigo::BigoRegionsGroup]) -> Vec<SelectorOption> {
    let mut options = Vec::new();
    for g in groups {
        let parent_value = format!("group:{}", g.id);
        options.push(SelectorOption {
            value: parent_value.clone(),
            label: g.label.clone(),
            hint: None,
            parent: None,
        });
        for r in &g.regions {
            options.push(SelectorOption {
                value: r.code.clone(),
                label: r.label.clone(),
                hint: None,
                parent: Some(parent_value.clone()),
            });
        }
    }
    options
}

fn sub_platform_options(list: &[BaoyuSubPlatform]) -> Vec<SelectorOption> {
    list.iter()
        .map(|p| {
            let label = if !p.name.is_empty() {
                p.name.clone()
            } else if !p.channel.is_empty() {
                p.channel.clone()
            } else {
                p.id.to_string()
            };
            let hint = (p.room_count > 0).then(|| format!("{} 个房间", p.room_count));
            SelectorOption {
                value: p.id.to_string(),
                label,
                hint,
                parent: None,
            }
        })
        .collect()
}

fn soop_category_options(
    themes: &[crate::adapters::soop::SoopCategoryTheme],
) -> Vec<SelectorOption> {
    let mut adult_label: Option<String> = None;
    for t in themes {
        for sec in &t.groups {
            for c in &sec.categories {
                if c.id == SOOP_ADULT_CATE {
                    let name = if c.name.is_empty() {
                        c.id.clone()
                    } else {
                        c.name.clone()
                    };
                    let clean = strip_parens(&name);
                    adult_label = Some(if clean.is_empty() { name } else { clean });
                }
            }
        }
    }
    let mut options = Vec::new();
    for t in themes {
        let theme_value = format!("theme:{}", t.id);
        options.push(SelectorOption {
            value: theme_value.clone(),
            label: t.name.clone(),
            hint: None,
            parent: None,
        });
        for sec in &t.groups {
            for c in &sec.categories {
                if c.id == SOOP_ADULT_CATE {
                    continue;
                }
                let base = if c.name.is_empty() {
                    c.id.clone()
                } else {
                    c.name.clone()
                };
                let label = if c.view_cnt > 0 {
                    format!("{base} {}", group_digits(c.view_cnt))
                } else {
                    base
                };
                options.push(SelectorOption {
                    value: c.id.clone(),
                    label,
                    hint: None,
                    parent: Some(theme_value.clone()),
                });
            }
        }
    }
    if let Some(label) = adult_label {
        let adult_theme = SOOP_ADULT_THEME.to_string();
        options.push(SelectorOption {
            value: adult_theme.clone(),
            label,
            hint: None,
            parent: None,
        });
        options.push(SelectorOption {
            value: SOOP_ADULT_CATE.to_string(),
            label: "19+".into(),
            hint: None,
            parent: Some(adult_theme),
        });
    }
    options
}

fn strip_parens(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' | '（' => depth += 1,
            ')' | '）' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::add_model::SelectorOptions;

    #[test]
    fn helper_formatting() {
        assert_eq!(strip_parens("成人（19+）"), "成人");
        assert_eq!(group_digits(1234567), "1,234,567");
    }

    #[test]
    fn options_shape_for_soop_is_cascade() {
        let model = crate::add_model::add_model_for("soop")
            .unwrap()
            .candidate
            .unwrap();
        let sel = model.selectors.iter().find(|s| s.key == "tab").unwrap();
        match &sel.options {
            SelectorOptions::Dynamic { source } => assert_eq!(source, "soop_categories"),
            _ => panic!("soop 分类应为动态源"),
        }
    }

    #[test]
    fn options_shape_for_bigo_is_dynamic_cascade() {
        let model = crate::add_model::add_model_for("bigo")
            .unwrap()
            .candidate
            .unwrap();
        let sel = model.selectors.iter().find(|s| s.key == "tab").unwrap();
        match &sel.options {
            SelectorOptions::Dynamic { source } => assert_eq!(source, "bigo_regions"),
            _ => panic!("bigo 地区应为动态源"),
        }
        assert_eq!(sel.group_label.as_deref(), Some("大洲"));
        assert_eq!(sel.label, "地区");
        let groups = crate::adapters::bigo::bigo_region_fallback_groups();
        let opts = bigo_region_options(&groups);
        assert!(opts
            .iter()
            .any(|o| o.value == "ALL" && o.parent.as_deref() == Some("group:ALL")));
        assert!(opts.iter().any(|o| o.value == "IN" && o.label == "印度"));
    }
}
