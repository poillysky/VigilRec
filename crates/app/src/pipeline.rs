//! 配置 → 后处理流水线（`pipeline.stages` → `post::Pipeline`）。
//!
//! ## 为什么需要这一层
//!
//! `crates/post` 的 `Pipeline` 是 DAG（节点 + 连线 + 参数），而配置文件里只有
//! 一条扁平的 `pipeline.stages` 列表（`04-L0基础层.md` §86-95 的五段）。
//! 两者不是同一个东西：DAG 允许任意拓扑、多输入、复用节点；配置列表只是
//! 「哪几个内置节点要开」。翻译规则必须写在一处，否则
//! `PUT /api/config` 之后的行为就取决于「谁先读到新配置」。
//!
//! ## 翻译规则
//!
//! - 每个 stage 变成一个节点，`node_id` = stage 名，`module_id` = 同名模块。
//! - **连线一律接到虚拟根 `"0"`**：内置节点全是「视频文件进、视频文件出」，
//!   串起来（`gen_srt` → `extract_cover`）会让 `extract_cover` 收到的输入
//!   变成 `gen_srt` 的产物——而 `gen_srt` 只额外产出一个 `.srt` 旁文件，
//!   视频本身原样透传，串行毫无收益，反而把 `compute_dirty_nodes` 的
//!   增量判定拖成一条链（改一处全链重跑）。
//! - `enabled: false` 的 stage **不进 Pipeline**：`post` 的
//!   `build_effective_pipeline` 会把 `!enabled` 的节点当「透传保留」，
//!   那是给「用户临时关掉某节点但下游连线还在」用的；配置层面关掉就是不存在。
//! - 未知 stage（如 `cloud_upload` / `custom_command`）直接跳过并记 warn：
//!   它们在文档里是「预留」，`post` 里没有对应模块，硬塞进去会让
//!   `first_missing_module` 每次后处理都报「模块缺失」，把正常录制全标成失败。

use std::collections::BTreeMap;

use vigilrec_config::Config;
use vigilrec_post::dag::{NodeInputRef, Pipeline, PipelineNode, ROOT_NODE_ID};
use vigilrec_post::{builtin_module_infos, module_map, node_infos, notify_node_infos, ModuleInfo};

/// `post` 认识的模块 id 全集（内置节点 + 通知节点）。
pub fn known_modules() -> Vec<ModuleInfo> {
    let mut all = builtin_module_infos();
    all.extend(node_infos());
    all.extend(notify_node_infos());
    all
}

/// 模块查找器（`ModuleLookup` 要的是 `&dyn Fn(&str) -> Option<ModuleInfo>`，
/// 这里返回拥有所有权的闭包，调用方借用它）。
pub fn lookup() -> impl Fn(&str) -> Option<ModuleInfo> {
    let map: BTreeMap<String, ModuleInfo> = module_map(known_modules());
    move |id: &str| map.get(id).cloned()
}

/// 把 `pipeline.stages` 翻成 `Pipeline`。
pub fn from_config(cfg: &Config) -> Pipeline {
    let known: BTreeMap<String, ModuleInfo> = module_map(known_modules());
    let mut pipeline = Pipeline::new();
    for stage in &cfg.pipeline.stages {
        if !stage.enabled.unwrap_or(false) {
            continue;
        }
        if !known.contains_key(&stage.name) {
            tracing::warn!(
                stage = %stage.name,
                "pipeline.stages 里的节点没有对应模块（文档里属预留），已跳过"
            );
            continue;
        }
        let mut node = PipelineNode::new(stage.name.clone(), stage.name.clone())
            .with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0));
        if let Some(opts) = &stage.options {
            for (k, v) in opts {
                // YAML 值要转成 JSON：`post` 的参数表是 `serde_json::Value`，
                // 而 `serde_yaml::Value` 与它的 `Number` 语义不同（YAML 允许
                // `10` 解析成整数、`"10"` 解析成字符串，两者模块都要能收）。
                if let Ok(j) = serde_json::to_value(yaml_to_json(v)) {
                    node = node.with_param(k.clone(), j);
                }
            }
        }
        pipeline.push(node);
    }
    pipeline
}

/// `serde_yaml::Value` → `serde_json::Value`（经 `serde_json::to_value` 中转）。
fn yaml_to_json(v: &serde_yaml::Value) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

/// 已启用的节点个数（用于判断「用户到底有没有开后处理」）。
///
/// 与 `from_config(&cfg).nodes.is_empty()` 等价，但不需要建整棵 DAG——
/// 引擎在每次录制收尾时都要问一次，建 DAG 会白白克隆一遍模块表。
pub fn enabled_count(cfg: &Config) -> usize {
    cfg.pipeline
        .stages
        .iter()
        .filter(|s| s.enabled.unwrap_or(false))
        .count()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use vigilrec_config::PipelineStage;

    fn cfg_with(stages: Vec<PipelineStage>) -> Config {
        let mut c = Config::default();
        c.normalize();
        c.pipeline.stages = stages;
        c
    }

    fn stage(name: &str, enabled: bool) -> PipelineStage {
        PipelineStage {
            name: name.to_string(),
            enabled: Some(enabled),
            options: None,
        }
    }

    #[test]
    fn enabled_count_matches_translation() {
        let mut cfg = Config::default();
        cfg.normalize();
        assert_eq!(enabled_count(&cfg), 0, "默认全关");
        assert!(from_config(&cfg).nodes.is_empty());

        cfg.pipeline.stages = vec![
            vigilrec_config::PipelineStage {
                name: "gen_srt".into(),
                enabled: Some(true),
                options: None,
            },
            vigilrec_config::PipelineStage {
                name: "extract_cover".into(),
                enabled: Some(false),
                options: None,
            },
        ];
        assert_eq!(enabled_count(&cfg), 1);
        assert_eq!(from_config(&cfg).nodes.len(), 1);
    }

    #[test]
    fn disabled_stages_are_dropped() {
        let c = cfg_with(vec![stage("gen_srt", false), stage("extract_cover", true)]);
        let p = from_config(&c);
        assert_eq!(p.nodes.len(), 1);
        assert_eq!(p.nodes[0].node_id, "extract_cover");
    }

    #[test]
    fn unknown_stage_is_skipped_not_fatal() {
        let c = cfg_with(vec![stage("cloud_upload", true), stage("gen_srt", true)]);
        let p = from_config(&c);
        assert_eq!(p.nodes.len(), 1, "cloud_upload 没有模块，必须跳过");
        assert_eq!(p.nodes[0].node_id, "gen_srt");
    }

    #[test]
    fn nodes_wire_to_virtual_root() {
        let c = cfg_with(vec![stage("gen_srt", true)]);
        let p = from_config(&c);
        let n = &p.nodes[0];
        assert_eq!(n.inputs.len(), 1);
        assert_eq!(n.inputs[&0].node_id, ROOT_NODE_ID);
    }

    #[test]
    fn options_become_json_params() {
        let mut s = stage("extract_cover", true);
        let mut opts = BTreeMap::new();
        opts.insert("at_sec".to_string(), serde_yaml::Value::from(12));
        s.options = Some(opts);
        let p = from_config(&cfg_with(vec![s]));
        assert_eq!(
            p.nodes[0].params.get("at_sec"),
            Some(&serde_json::json!(12))
        );
    }

    #[test]
    fn empty_config_yields_empty_pipeline() {
        let p = from_config(&cfg_with(Vec::new()));
        assert!(p.nodes.is_empty());
    }

    #[test]
    fn every_known_stage_has_a_module() {
        let known = module_map(known_modules());
        for name in ["gen_srt", "extract_cover", "audio_convert", "emby_metadata"] {
            assert!(known.contains_key(name), "{name} 应有模块");
        }
        assert!(!known.contains_key("cloud_upload"));
    }
}
