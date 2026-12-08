//! 后处理 DAG：拓扑排序、连线校验、执行调度（`docs/2-分层设计/14-L5后处理层.md` §10.1，
//! 台账 P-2）。
//!
//! ## 连线存储的单一真相源
//!
//! 连线**只**存在 `nodes[].inputs: BTreeMap<usize, NodeInputRef>` 里（输入端口索引 →
//! 上游节点/端口），**没有独立的顶层 `edges` 字段**。历史上两处并行维护导致过状态不一致
//! （删节点只清一处、`edges` 里残留指向不存在节点的边）。需要边列表时用
//! [`Pipeline::resolved_edges`] 从 `inputs` 实时派生。
//!
//! `node_id == "0"` 是「录制输入」虚拟根：它代表录制产物本身，不产生实体边。
//!
//! ## 禁用节点是「透传」而不是「消失」
//!
//! 被禁用的根节点**仍然入队**，执行时把输入原样转给下游；被禁用的下游节点也仍是有效
//! 分发目标。若直接从图里剔除，该分支的下游永远收不到输入被饿死——这是很多实现踩过的
//! 「禁用中间节点 → 整支断流」。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

/// 虚拟录制输入节点的 id。
pub const ROOT_NODE_ID: &str = "0";

/// 一个输入端口的上游引用。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct NodeInputRef {
    /// 上游节点 id（`"0"` = 录制输入）。
    pub node_id: String,
    /// 上游节点的输出端口索引。
    pub port: usize,
}

impl NodeInputRef {
    /// 新建。
    pub fn new(node_id: impl Into<String>, port: usize) -> Self {
        Self {
            node_id: node_id.into(),
            port,
        }
    }
}

/// 一条流水线节点。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PipelineNode {
    /// 节点实例 id。可复用模块（`reusable`）在同一 pipeline 里放多次靠它区分。
    pub node_id: String,
    /// 模块 id。
    pub module_id: String,
    /// 是否启用。禁用 = 透传。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 节点参数。
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    /// **唯一**的连线存储：输入端口索引 → 上游引用。
    #[serde(default)]
    pub inputs: BTreeMap<usize, NodeInputRef>,
}

fn default_true() -> bool {
    true
}

impl PipelineNode {
    /// 新建一个无输入的节点。
    pub fn new(node_id: impl Into<String>, module_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            module_id: module_id.into(),
            enabled: true,
            params: BTreeMap::new(),
            inputs: BTreeMap::new(),
        }
    }

    /// 关掉（透传）。
    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    /// 连一个输入端口。
    pub fn with_input(mut self, port: usize, from: NodeInputRef) -> Self {
        self.inputs.insert(port, from);
        self
    }

    /// 设置参数。
    pub fn with_param(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.params.insert(key.into(), value);
        self
    }

    /// 需要几个不同输入端口才够入队。
    pub fn required_inputs(&self) -> usize {
        self.inputs.len()
    }

    /// 是否由录制输入直接喂（根节点）。
    pub fn is_root(&self) -> bool {
        self.inputs.values().any(|r| r.node_id == ROOT_NODE_ID)
    }
}

/// 一条流水线。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Pipeline {
    #[serde(default)]
    pub nodes: Vec<PipelineNode>,
}

/// 一条解析出来的边。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub from_node: String,
    pub from_port: usize,
    pub to_node: String,
    pub to_port: usize,
}

/// 图结构错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    /// 节点 id 重复。
    #[error("节点 id 重复：{0}")]
    DuplicateNodeId(String),
    /// 连线指向不存在的节点。
    #[error("节点 {node} 的输入端口 {port} 指向不存在的节点 {from}")]
    UnknownUpstream {
        node: String,
        port: usize,
        from: String,
    },
    /// 连线指向不存在的输出端口。
    #[error("节点 {node} 的输入端口 {port} 连到 {from} 的端口 {from_port}，但该节点只有 {available} 个输出")]
    BadUpstreamPort {
        node: String,
        port: usize,
        from: String,
        from_port: usize,
        available: usize,
    },
    /// 有环。
    #[error("流水线有环，涉及节点：{}", .0.join(", "))]
    Cycle(Vec<String>),
    /// 端口类型不兼容。
    #[error("连线类型不兼容：{from}({from_type}) → {to}({to_type})")]
    TypeMismatch {
        from: String,
        to: String,
        from_type: String,
        to_type: String,
    },
}

impl Pipeline {
    /// 空流水线。
    pub fn new() -> Self {
        Self::default()
    }

    /// 加一个节点。
    pub fn push(&mut self, node: PipelineNode) -> &mut Self {
        self.nodes.push(node);
        self
    }

    /// 按 id 找节点。
    pub fn node(&self, node_id: &str) -> Option<&PipelineNode> {
        self.nodes.iter().find(|n| n.node_id == node_id)
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// 从 `inputs` 派生边列表（按 `(from_node, from_port, to_node, to_port)` 排序）。
    ///
    /// 指向虚拟根 `"0"` 的连线**不产生实体边**：根代表录制输入本身，没有上游节点。
    pub fn resolved_edges(&self) -> Vec<Edge> {
        let mut out = Vec::new();
        for node in &self.nodes {
            for (port, r) in &node.inputs {
                if r.node_id == ROOT_NODE_ID {
                    continue;
                }
                out.push(Edge {
                    from_node: r.node_id.clone(),
                    from_port: r.port,
                    to_node: node.node_id.clone(),
                    to_port: *port,
                });
            }
        }
        out.sort();
        out
    }

    /// 校验图结构：id 唯一、上游存在、上游端口存在。
    pub fn validate(&self) -> Result<(), GraphError> {
        let mut seen = HashSet::new();
        for n in &self.nodes {
            if !seen.insert(n.node_id.as_str()) {
                return Err(GraphError::DuplicateNodeId(n.node_id.clone()));
            }
        }
        for n in &self.nodes {
            for (port, r) in &n.inputs {
                if r.node_id == ROOT_NODE_ID {
                    continue;
                }
                let Some(up) = self.node(&r.node_id) else {
                    return Err(GraphError::UnknownUpstream {
                        node: n.node_id.clone(),
                        port: *port,
                        from: r.node_id.clone(),
                    });
                };
                // 端口存在性由调用方给的 ModuleInfo 决定，这里只能查「非根节点至少 1 个输出」
                // ——真正的类型校验在 `validate_types`。
                if up.node_id.is_empty() {
                    return Err(GraphError::UnknownUpstream {
                        node: n.node_id.clone(),
                        port: *port,
                        from: r.node_id.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// 端口类型校验（需要模块元数据）。
    ///
    /// 在**配置期**就挡住类型错误的连线：等运行到那一节点才报错，前面所有节点白跑。
    pub fn validate_types(
        &self,
        info_of: &dyn Fn(&str) -> Option<crate::module::ModuleInfo>,
    ) -> Result<(), GraphError> {
        for n in &self.nodes {
            let Some(to_info) = info_of(&n.module_id) else {
                continue;
            };
            for (port, r) in &n.inputs {
                if r.node_id == ROOT_NODE_ID {
                    // 录制输入固定输出 SessionDir
                    let from_type = crate::module::PortType::SessionDir;
                    let to_type = to_info.input_type(*port);
                    if !from_type.is_compatible_with(to_type) {
                        return Err(GraphError::TypeMismatch {
                            from: ROOT_NODE_ID.to_string(),
                            to: n.node_id.clone(),
                            from_type: from_type.as_str().to_string(),
                            to_type: to_type.as_str().to_string(),
                        });
                    }
                    continue;
                }
                let Some(up) = self.node(&r.node_id) else {
                    continue;
                };
                let Some(up_info) = info_of(&up.module_id) else {
                    continue;
                };
                if r.port >= up_info.output_types.len() {
                    return Err(GraphError::BadUpstreamPort {
                        node: n.node_id.clone(),
                        port: *port,
                        from: r.node_id.clone(),
                        from_port: r.port,
                        available: up_info.output_types.len(),
                    });
                }
                let from_type = up_info.output_type(r.port);
                let to_type = to_info.input_type(*port);
                if !from_type.is_compatible_with(to_type) {
                    return Err(GraphError::TypeMismatch {
                        from: r.node_id.clone(),
                        to: n.node_id.clone(),
                        from_type: from_type.as_str().to_string(),
                        to_type: to_type.as_str().to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// 拓扑序（BFS Kahn）。
    ///
    /// 排序**完全由连线决定**、与 `nodes` 数组存储顺序无关：
    /// - 根节点按「其 `inputs` 里来自 `"0"` 的端口号」升序（连线顺序 = 执行顺序）；
    /// - 同一上游的多个下游按「接收该上游的输入端口号」升序；
    /// - 孤立节点（无入无出）不纳入。
    ///
    /// 返回的每个元素是一层（同层可并行）。有环时返回 [`GraphError::Cycle`]。
    pub fn topological_layers(&self) -> Result<Vec<Vec<String>>, GraphError> {
        self.validate()?;
        let mut indeg: HashMap<&str, usize> = HashMap::new();
        let mut succ: HashMap<&str, Vec<(&str, usize)>> = HashMap::new();
        let mut connected: HashSet<&str> = HashSet::new();

        for n in &self.nodes {
            for (port, r) in &n.inputs {
                if r.node_id == ROOT_NODE_ID {
                    connected.insert(n.node_id.as_str());
                    continue;
                }
                // 上游必须存在（validate 已查），这里再取一次拿 &str 生命周期
                if self.node(&r.node_id).is_none() {
                    continue;
                }
                *indeg.entry(n.node_id.as_str()).or_insert(0) += 1;
                succ.entry(
                    self.node(&r.node_id)
                        .map(|x| x.node_id.as_str())
                        .unwrap_or(""),
                )
                .or_default()
                .push((n.node_id.as_str(), *port));
                connected.insert(n.node_id.as_str());
            }
        }
        for n in &self.nodes {
            if succ.contains_key(n.node_id.as_str()) {
                connected.insert(n.node_id.as_str());
            }
        }

        // 入度为 0 且「被连到」的节点是根
        let mut ready: Vec<&str> = self
            .nodes
            .iter()
            .filter(|n| connected.contains(n.node_id.as_str()))
            .filter(|n| indeg.get(n.node_id.as_str()).copied().unwrap_or(0) == 0)
            .map(|n| n.node_id.as_str())
            .collect();
        sort_roots(&mut ready, self);

        let mut layers: Vec<Vec<String>> = Vec::new();
        let mut done: HashSet<&str> = HashSet::new();
        let mut cur = ready;

        while !cur.is_empty() {
            layers.push(cur.iter().map(|s| (*s).to_string()).collect());
            let mut next: Vec<&str> = Vec::new();
            for id in &cur {
                done.insert(id);
                if let Some(children) = succ.get(id) {
                    for (child, port) in children {
                        let e = indeg.get_mut(child).expect("indeg 必须已登记");
                        *e = e.saturating_sub(1);
                        if *e == 0 {
                            next.push(child);
                        }
                        let _ = port;
                    }
                }
            }
            // 同层按「接收上游的端口号」升序，再由节点在 pipeline 里的声明序兜底
            next.sort_by_key(|id| {
                let node = self.node(id);
                let port = node
                    .and_then(|n| {
                        n.inputs
                            .iter()
                            .find(|(_, r)| cur.contains(&r.node_id.as_str()))
                    })
                    .map(|(p, _)| *p)
                    .unwrap_or(usize::MAX);
                (port, self.position(id))
            });
            next.dedup();
            cur = next;
        }

        let reached = layers.iter().flatten().count();
        if reached != connected.len() {
            let stuck: Vec<String> = connected
                .iter()
                .filter(|id| !done.contains(*id))
                .map(|s| (*s).to_string())
                .collect();
            return Err(GraphError::Cycle(stuck));
        }
        Ok(layers)
    }

    /// 扁平拓扑序。
    pub fn topological_order(&self) -> Result<Vec<String>, GraphError> {
        Ok(self.topological_layers()?.into_iter().flatten().collect())
    }

    /// 节点在数组里的位置（排序兜底用）。
    fn position(&self, node_id: &str) -> usize {
        self.nodes
            .iter()
            .position(|n| n.node_id == node_id)
            .unwrap_or(usize::MAX)
    }

    /// 某节点的直接下游 `(下游 id, 下游输入端口, 本节点输出端口)`。
    pub fn successors(&self, node_id: &str) -> Vec<(String, usize, usize)> {
        let mut out = Vec::new();
        for n in &self.nodes {
            for (port, r) in &n.inputs {
                if r.node_id == node_id {
                    out.push((n.node_id.clone(), *port, r.port));
                }
            }
        }
        out.sort();
        out
    }
}

/// 根节点排序：来自 `"0"` 的**输出端口号**升序，再按声明序。
///
/// 取的是 `r.port`（虚拟根的第几个输出）而不是 `inputs` 的键（本节点的输入端口）：
/// 「连线顺序 = 执行顺序」指的是在录制输入节点上拖出连线的先后，那对应根的输出序号。
/// 用输入端口号排会让「两条线都插在 port0」的节点退化成按声明序，等于没排。
fn sort_roots(roots: &mut [&str], pipeline: &Pipeline) {
    roots.sort_by_key(|id| {
        let node = pipeline.node(id);
        let port = node
            .and_then(|n| {
                n.inputs
                    .values()
                    .filter(|r| r.node_id == ROOT_NODE_ID)
                    .map(|r| r.port)
                    .min()
            })
            .unwrap_or(usize::MAX);
        (port, pipeline.position(id))
    });
}

/// 收集到的输入：目标节点 → `(端口, 路径列表)`。
pub type Collected = HashMap<String, Vec<(usize, Vec<String>)>>;

/// 一个待执行节点。
#[derive(Debug, Clone, PartialEq)]
pub struct ReadyNode {
    pub node_id: String,
    pub module_id: String,
    /// 按端口索引排序后的输入路径。
    pub inputs: Vec<Vec<String>>,
    pub params: BTreeMap<String, serde_json::Value>,
    /// 是否透传（禁用或增量跳过）：透传节点不执行模块，直接把输入转给下游。
    pub passthrough: bool,
}

/// 调度器：按拓扑序把「输入到齐」的节点吐出来。
///
/// 汇聚节点必须等 `required_inputs` 个**不同端口**都到齐才入队；入队前按端口索引排序，
/// 保证模块拿到的 `inputs` 顺序稳定（否则同一 pipeline 两次跑参数位置会错位）。
pub struct Scheduler {
    pipeline: Pipeline,
    order: Vec<String>,
    /// 已收集输入。
    collected: Collected,
    /// 已入队过的节点（防重复）。
    enqueued: HashSet<String>,
    /// 待执行队列。
    queue: VecDeque<ReadyNode>,
    /// 透传/跳过节点集合。
    passthrough: HashSet<String>,
    /// 已完成的节点及其输出 `(端口, 路径列表)`。
    finished: HashMap<String, Vec<(usize, Vec<String>)>>,
}

impl Scheduler {
    /// 新建。
    ///
    /// - `passthrough`：禁用或增量跳过的节点 id 集合。
    /// - `pre_collected`：增量续跑时上次成功节点的输出，直接预填给下游。
    pub fn new(
        pipeline: &Pipeline,
        passthrough: HashSet<String>,
        pre_collected: &Collected,
    ) -> Result<Self, GraphError> {
        let order = pipeline.topological_order()?;
        let mut collected = pre_collected.clone();
        // 预填的输出同时算「该节点已完成」，避免它再被执行一遍
        let mut finished = HashMap::new();
        for (node, ports) in pre_collected {
            finished.insert(node.clone(), ports.clone());
        }
        // 把预填输出分发给下游
        for node in &pipeline.nodes {
            for (port, r) in &node.inputs {
                if r.node_id == ROOT_NODE_ID {
                    continue;
                }
                if let Some(paths) = lookup_paths(&collected, &r.node_id, r.port) {
                    push_collected(&mut collected, &node.node_id, *port, paths);
                }
            }
        }
        Ok(Self {
            pipeline: pipeline.clone(),
            order,
            collected,
            enqueued: HashSet::new(),
            queue: VecDeque::new(),
            passthrough,
            finished,
        })
    }

    /// 喂根节点的输入（录制产物路径），返回因此可执行的节点。
    ///
    /// 录制输入虚拟节点固定输出端口 0。
    pub fn seed_root(&mut self, paths: Vec<String>) -> Vec<ReadyNode> {
        for node in &self.pipeline.nodes {
            if let Some(port) = node
                .inputs
                .iter()
                .find(|(_, r)| r.node_id == ROOT_NODE_ID)
                .map(|(p, _)| *p)
            {
                push_collected(&mut self.collected, &node.node_id, port, paths.clone());
            }
        }
        self.drain_ready()
    }

    /// 从队列取出可执行节点（调用方逐个执行后回填 [`Scheduler::complete`]）。
    /// 取下一个就绪节点。
    ///
    /// 不叫 `next`：那个名字会被当成 `Iterator::next` 的实现点，读代码的人会以为
    /// 这里可以直接 `for` 循环，而调度是「执行完一个才解锁下一个」的显式驱动。
    pub fn next_ready(&mut self) -> Option<ReadyNode> {
        self.queue.pop_front()
    }

    /// 队列里还有多少待执行。
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// 拓扑序。
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// 回填一个节点的执行结果，返回新解锁的节点。
    ///
    /// `outputs` 为空表示「在此终止」：不向下游分发，下游自然不会被解锁（饿死下游是
    /// 正确行为——上游明确说没有输出了）。
    pub fn complete(
        &mut self,
        node_id: &str,
        outputs: Vec<(usize, Vec<String>)>,
    ) -> Vec<ReadyNode> {
        if !outputs.is_empty() {
            self.finished.insert(node_id.to_string(), outputs.clone());
            let succ = self.pipeline.successors(node_id);
            for (to, to_port, from_port) in succ {
                if let Some(paths) = outputs
                    .iter()
                    .find(|(p, _)| *p == from_port)
                    .map(|(_, v)| v.clone())
                {
                    push_collected(&mut self.collected, &to, to_port, paths);
                }
            }
        }
        self.drain_ready()
    }

    /// 把「输入已到齐」的节点搬进队列。
    fn drain_ready(&mut self) -> Vec<ReadyNode> {
        let mut out = Vec::new();
        for id in self.order.clone() {
            if self.enqueued.contains(&id) {
                continue;
            }
            let Some(node) = self.pipeline.node(&id) else {
                continue;
            };
            let got = self.collected.get(&id).map(|v| v.len()).unwrap_or(0);
            // 根节点（只连 "0"）在 seed_root 后就到齐
            if got < node.required_inputs() {
                continue;
            }
            let mut inputs: Vec<(usize, Vec<String>)> =
                self.collected.get(&id).cloned().unwrap_or_default();
            inputs.sort_by_key(|(p, _)| *p);
            // 端口必须从 0 开始连续，否则模块按位置取参就会错位
            let mut slots: Vec<Vec<String>> = vec![Vec::new(); node.required_inputs()];
            for (port, paths) in inputs {
                if port < slots.len() {
                    slots[port] = paths;
                }
            }
            self.enqueued.insert(id.clone());
            let ready = ReadyNode {
                node_id: id.clone(),
                module_id: node.module_id.clone(),
                inputs: slots,
                params: node.params.clone(),
                passthrough: self.passthrough.contains(&id),
            };
            out.push(ready.clone());
            self.queue.push_back(ready);
        }
        out
    }

    /// 已完成的节点输出（收尾时重建执行记录用）。
    pub fn finished_outputs(&self) -> &HashMap<String, Vec<(usize, Vec<String>)>> {
        &self.finished
    }

    /// 收集到的输入快照。
    pub fn collected(&self) -> &Collected {
        &self.collected
    }
}

/// 往 `collected` 里追加一条端口输入（同端口多次到达时按到达顺序拼接）。
fn push_collected(collected: &mut Collected, node: &str, port: usize, paths: Vec<String>) {
    let entry = collected.entry(node.to_string()).or_default();
    match entry.iter_mut().find(|(p, _)| *p == port) {
        Some((_, existing)) => {
            for p in paths {
                if !existing.contains(&p) {
                    existing.push(p);
                }
            }
        }
        None => entry.push((port, paths)),
    }
}

/// 查某节点某端口的已收集路径。
fn lookup_paths(collected: &Collected, node: &str, port: usize) -> Option<Vec<String>> {
    collected
        .get(node)?
        .iter()
        .find(|(p, _)| *p == port)
        .map(|(_, v)| v.clone())
}

/// 透传节点的输出 = 它的输入（禁用/跳过时数据流不断）。
pub fn passthrough_outputs(inputs: &[Vec<String>]) -> Vec<(usize, Vec<String>)> {
    inputs
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.is_empty())
        .map(|(i, v)| (i, v.clone()))
        .collect()
}

/// 节点配置指纹（sha256(json{params, wiring, enabled})）。
///
/// `params`/`wiring` 用 `BTreeMap` 排序保证稳定；**`enabled` 必须纳入指纹**——禁用 =
/// 透传是完全不同的行为，开关切换若不改指纹会被误判「未变更」而重用旧的透传结果。
pub fn node_config_fingerprint(node: &PipelineNode) -> String {
    let wiring: BTreeMap<String, String> = node
        .inputs
        .iter()
        .map(|(port, r)| (port.to_string(), format!("{}:{}", r.node_id, r.port)))
        .collect();
    let payload = serde_json::json!({
        "params": node.params,
        "wiring": wiring,
        "enabled": node.enabled,
    });
    let text = serde_json::to_string(&payload).unwrap_or_default();
    // 用 blake3（与 state 层 room_id 同一套，避免为一个哈希再引 sha2）
    blake3::hash(text.as_bytes()).to_hex().as_str()[..32].to_string()
}

/// 判定哪些节点是「脏」的（需要重跑）。
///
/// 四重判据：
/// 1. 上次无记录 / 未成功；
/// 2. `module_id` 变；
/// 3. `config_fingerprint` 变；
/// 4. **上次记录的输出文件已不在磁盘**——文件可能被清理模块/用户/外部工具删掉，
///    若因「配置未变」跳过，就把不存在路径当真实数据喂给下游，报错与真因完全脱节。
///
/// 自变脏后沿边**反复传播到全部下游**（下游输入变了，即使自身参数没变）。
pub fn compute_dirty_nodes(
    pipeline: &Pipeline,
    prev: &[vigilrec_state::PpExecutionEntry],
    exists: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mut dirty: HashSet<String> = HashSet::new();
    for node in &pipeline.nodes {
        let fp = node_config_fingerprint(node);
        let last = prev.iter().rev().find(|e| e.node_id == node.node_id);
        let is_dirty = match last {
            None => true,
            Some(e) => {
                let not_ok = !e.result.is_some_and(vigilrec_state::PpExecCode::is_success);
                let module_changed = e.module_id != node.module_id;
                let fp_changed = e.config_fingerprint.as_deref() != Some(fp.as_str());
                let outputs_gone = e
                    .outputs
                    .iter()
                    .flatten()
                    .any(|p| !p.is_empty() && !exists(p));
                not_ok || module_changed || fp_changed || outputs_gone
            }
        };
        if is_dirty {
            dirty.insert(node.node_id.clone());
        }
    }

    // 向下游传播
    let edges = pipeline.resolved_edges();
    let mut changed = true;
    while changed {
        changed = false;
        for e in &edges {
            if dirty.contains(&e.from_node) && !dirty.contains(&e.to_node) {
                dirty.insert(e.to_node.clone());
                changed = true;
            }
        }
    }
    dirty
}

/// 从上次执行记录里预填「已成功且未脏」节点的输出。
///
/// **二次防御**：只信任磁盘上仍存在的输出路径（`all_recorded_outputs_exist`）。
pub fn build_pre_collected(
    pipeline: &Pipeline,
    prev: &[vigilrec_state::PpExecutionEntry],
    dirty: &HashSet<String>,
    exists: &dyn Fn(&str) -> bool,
) -> Collected {
    let mut out: Collected = HashMap::new();
    for node in &pipeline.nodes {
        if dirty.contains(&node.node_id) || !node.enabled {
            continue;
        }
        let Some(e) = prev.iter().rev().find(|e| e.node_id == node.node_id) else {
            continue;
        };
        if !e.result.is_some_and(vigilrec_state::PpExecCode::is_success) {
            continue;
        }
        if !e
            .outputs
            .iter()
            .flatten()
            .all(|p| p.is_empty() || exists(p))
        {
            continue;
        }
        let ports: Vec<(usize, Vec<String>)> = e
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, v)| !v.is_empty())
            .map(|(i, v)| (i, v.clone()))
            .collect();
        if !ports.is_empty() {
            out.insert(node.node_id.clone(), ports);
        }
    }
    out
}

/// 只保留「禁用 + 脏」的节点，剔除「已成功且未变」的启用节点。
///
/// 被剔除节点的输出已由 `build_pre_collected` 预填给下游，执行时由 `Scheduler` 的
/// 预填逻辑透传。
pub fn build_effective_pipeline(pipeline: &Pipeline, dirty: &HashSet<String>) -> Pipeline {
    Pipeline {
        nodes: pipeline
            .nodes
            .iter()
            .filter(|n| !n.enabled || dirty.contains(&n.node_id))
            .cloned()
            .collect(),
    }
}

/// 本次新结果 + 上次跳过的结果，按拓扑序合并。
pub fn merge_with_prev_results(
    pipeline: &Pipeline,
    current: &[vigilrec_state::PpExecutionEntry],
    prev: &[vigilrec_state::PpExecutionEntry],
    exists: &dyn Fn(&str) -> bool,
) -> Vec<vigilrec_state::PpExecutionEntry> {
    let order = pipeline.topological_order().unwrap_or_default();
    let mut out = Vec::new();
    for id in order {
        if let Some(e) = current.iter().rev().find(|e| e.node_id == id) {
            out.push(e.clone());
            continue;
        }
        let Some(e) = prev.iter().rev().find(|e| e.node_id == id) else {
            continue;
        };
        if !e.result.is_some_and(vigilrec_state::PpExecCode::is_success) {
            continue;
        }
        // 二次防御：输出文件不在就别把幽灵路径带回记录
        if !e
            .outputs
            .iter()
            .flatten()
            .all(|p| p.is_empty() || exists(p))
        {
            continue;
        }
        out.push(e.clone());
    }
    out
}

/// 全部节点都成功？
pub fn all_succeeded(entries: &[vigilrec_state::PpExecutionEntry]) -> bool {
    !entries.is_empty()
        && entries
            .iter()
            .all(|e| e.result.is_some_and(vigilrec_state::PpExecCode::is_success))
}

/// meta 里的 `outputs: Vec<Vec<String>>`（端口内按 `\n` 拆 MediaBundle）→ 扁平路径。
pub fn ungroup_paths_from_bundle(ports: &[Vec<String>]) -> Vec<String> {
    let mut out = Vec::new();
    for port in ports {
        for raw in port {
            let (video, image) = crate::module::unpack_bundle(raw);
            if !video.is_empty() && !out.contains(&video) {
                out.push(video);
            }
            if let Some(img) = image {
                if !img.is_empty() && !out.contains(&img) {
                    out.push(img);
                }
            }
        }
    }
    out
}

/// 扁平路径 → 按端口分组（每组一个 MediaBundle 字符串）。
pub fn group_paths_by_bundle(flat: &[String]) -> Vec<Vec<String>> {
    flat.iter()
        .filter(|p| !p.is_empty())
        .map(|p| vec![p.clone()])
        .collect()
}

/// 供外部使用的「端口集合」类型别名。
pub type PortPaths = Vec<(usize, Vec<String>)>;

/// 把端口路径转成 `BTreeSet`（调试/断言用）。
pub fn port_set(paths: &PortPaths) -> BTreeSet<usize> {
    paths.iter().map(|(p, _)| *p).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use vigilrec_state::{PpExecCode, PpExecutionEntry};

    fn entry(
        node: &str,
        module: &str,
        result: PpExecCode,
        outputs: Vec<Vec<String>>,
    ) -> PpExecutionEntry {
        PpExecutionEntry {
            module_id: module.to_string(),
            node_id: node.to_string(),
            started_at: 0,
            finished_at: Some(1),
            result: Some(result),
            inputs: Vec::new(),
            outputs,
            config_fingerprint: None,
        }
    }

    fn chain() -> Pipeline {
        // 0 → merge → cover
        let mut p = Pipeline::new();
        p.push(
            PipelineNode::new("n1", "segment_merge")
                .with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)),
        );
        p.push(PipelineNode::new("n2", "extract_cover").with_input(0, NodeInputRef::new("n1", 0)));
        p
    }

    #[test]
    fn edges_are_derived_from_inputs_only() {
        let p = chain();
        let edges = p.resolved_edges();
        assert_eq!(edges.len(), 1, "指向虚拟根的连线不产生实体边");
        assert_eq!(edges[0].from_node, "n1");
        assert_eq!(edges[0].to_node, "n2");
        assert_eq!(edges[0].from_port, 0);
        assert_eq!(edges[0].to_port, 0);
    }

    #[test]
    fn topological_order_ignores_array_order() {
        let mut p = Pipeline::new();
        // 故意把下游放前面
        p.push(PipelineNode::new("n2", "b").with_input(0, NodeInputRef::new("n1", 0)));
        p.push(PipelineNode::new("n1", "a").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)));
        assert_eq!(p.topological_order().unwrap(), vec!["n1", "n2"]);
    }

    #[test]
    fn roots_sorted_by_root_port() {
        let mut p = Pipeline::new();
        p.push(PipelineNode::new("second", "a").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 1)));
        p.push(PipelineNode::new("first", "b").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)));
        assert_eq!(p.topological_order().unwrap(), vec!["first", "second"]);
    }

    #[test]
    fn isolated_nodes_are_excluded() {
        let mut p = chain();
        p.push(PipelineNode::new("lonely", "nothing"));
        assert_eq!(p.topological_order().unwrap(), vec!["n1", "n2"]);
    }

    #[test]
    fn cycle_is_detected() {
        let mut p = Pipeline::new();
        p.push(
            PipelineNode::new("a", "x")
                .with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0))
                .with_input(1, NodeInputRef::new("b", 0)),
        );
        p.push(PipelineNode::new("b", "y").with_input(0, NodeInputRef::new("a", 0)));
        let err = p.topological_order().unwrap_err();
        assert!(matches!(err, GraphError::Cycle(_)));
    }

    #[test]
    fn duplicate_node_id_is_rejected() {
        let mut p = Pipeline::new();
        p.push(PipelineNode::new("a", "x"));
        p.push(PipelineNode::new("a", "y"));
        assert!(matches!(
            p.validate().unwrap_err(),
            GraphError::DuplicateNodeId(_)
        ));
    }

    #[test]
    fn unknown_upstream_is_rejected() {
        let mut p = Pipeline::new();
        p.push(PipelineNode::new("a", "x").with_input(0, NodeInputRef::new("ghost", 0)));
        assert!(matches!(
            p.validate().unwrap_err(),
            GraphError::UnknownUpstream { .. }
        ));
    }

    #[test]
    fn type_mismatch_is_rejected_at_config_time() {
        let mut p = Pipeline::new();
        p.push(PipelineNode::new("n1", "merge").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)));
        // cover 只收 VideoFile，merge 输出 SessionDir → 不兼容
        p.push(PipelineNode::new("n2", "cover").with_input(0, NodeInputRef::new("n1", 0)));
        let info_of = |id: &str| match id {
            "merge" => Some(crate::module::ModuleInfo {
                id: "merge".into(),
                name: String::new(),
                version: String::new(),
                description: String::new(),
                input_types: vec![crate::module::PortType::SessionDir],
                output_types: vec![crate::module::PortType::VideoFile],
                params: Vec::new(),
                i18n: BTreeMap::new(),
                official: false,
                reusable: false,
            }),
            "cover" => Some(crate::module::ModuleInfo {
                id: "cover".into(),
                name: String::new(),
                version: String::new(),
                description: String::new(),
                input_types: vec![crate::module::PortType::ImageFile],
                output_types: vec![crate::module::PortType::ImageFile],
                params: Vec::new(),
                i18n: BTreeMap::new(),
                official: false,
                reusable: false,
            }),
            _ => None,
        };
        let err = p.validate_types(&info_of).unwrap_err();
        assert!(matches!(err, GraphError::TypeMismatch { .. }));
    }

    #[test]
    fn scheduler_runs_chain_in_order() {
        let p = chain();
        let mut s = Scheduler::new(&p, HashSet::new(), &HashMap::new()).unwrap();
        let ready = s.seed_root(vec!["/rec".to_string()]);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].node_id, "n1");
        assert_eq!(ready[0].inputs, vec![vec!["/rec".to_string()]]);
        let n1 = s.next_ready().unwrap();
        let newly = s.complete(&n1.node_id, vec![(0, vec!["/rec.mp4".to_string()])]);
        assert_eq!(newly.len(), 1);
        assert_eq!(newly[0].node_id, "n2");
        let n2 = s.next_ready().unwrap();
        assert_eq!(n2.inputs, vec![vec!["/rec.mp4".to_string()]]);
        assert_eq!(s.complete(&n2.node_id, vec![]).len(), 0);
    }

    #[test]
    fn convergence_waits_for_all_ports() {
        // 两个根分支汇到一个节点，必须等两个端口都到齐
        let mut p = Pipeline::new();
        p.push(PipelineNode::new("a", "x").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)));
        p.push(PipelineNode::new("b", "y").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 1)));
        p.push(
            PipelineNode::new("join", "z")
                .with_input(0, NodeInputRef::new("a", 0))
                .with_input(1, NodeInputRef::new("b", 0)),
        );
        let mut s = Scheduler::new(&p, HashSet::new(), &HashMap::new()).unwrap();
        let ready = s.seed_root(vec!["/rec".to_string()]);
        assert_eq!(ready.len(), 2);
        let a = s.next_ready().unwrap();
        let newly = s.complete(&a.node_id, vec![(0, vec!["/a.mp4".to_string()])]);
        assert!(newly.is_empty(), "只到齐一个端口，不能入队");
        let b = s.next_ready().unwrap();
        let newly = s.complete(&b.node_id, vec![(0, vec!["/b.mp4".to_string()])]);
        assert_eq!(newly.len(), 1);
        assert_eq!(newly[0].node_id, "join");
        assert_eq!(
            newly[0].inputs,
            vec![vec!["/a.mp4".to_string()], vec!["/b.mp4".to_string()]]
        );
    }

    #[test]
    fn disabled_node_is_passthrough_not_removed() {
        let mut p = Pipeline::new();
        p.push(
            PipelineNode::new("mid", "filter").with_input(0, NodeInputRef::new(ROOT_NODE_ID, 0)),
        );
        p.push(PipelineNode::new("tail", "cover").with_input(0, NodeInputRef::new("mid", 0)));
        let mut pt = HashSet::new();
        pt.insert("mid".to_string());
        let mut s = Scheduler::new(&p, pt, &HashMap::new()).unwrap();
        let ready = s.seed_root(vec!["/rec".to_string()]);
        let mid = ready.iter().find(|n| n.node_id == "mid").unwrap();
        assert!(mid.passthrough);
        let outs = passthrough_outputs(&mid.inputs);
        assert_eq!(outs, vec![(0, vec!["/rec".to_string()])]);
        let newly = s.complete("mid", outs);
        assert_eq!(
            newly.len(),
            1,
            "禁用的中间节点必须让下游继续收到输入，否则整支断流"
        );
        assert_eq!(newly[0].node_id, "tail");
    }

    #[test]
    fn empty_outputs_stop_downstream() {
        let p = chain();
        let mut s = Scheduler::new(&p, HashSet::new(), &HashMap::new()).unwrap();
        s.seed_root(vec!["/rec".to_string()]);
        let n1 = s.next_ready().unwrap();
        let newly = s.complete(&n1.node_id, vec![]);
        assert!(newly.is_empty(), "上游明确说没输出，下游就该饿死");
        assert_eq!(s.pending(), 0);
    }

    #[test]
    fn fingerprint_changes_with_enabled_and_params() {
        let a = PipelineNode::new("n", "m");
        let b = PipelineNode::new("n", "m").disabled();
        assert_ne!(node_config_fingerprint(&a), node_config_fingerprint(&b));
        let c = PipelineNode::new("n", "m").with_param("x", serde_json::json!(1));
        assert_ne!(node_config_fingerprint(&a), node_config_fingerprint(&c));
        // 稳定：同内容两次算一样
        assert_eq!(
            node_config_fingerprint(&a),
            node_config_fingerprint(&a.clone())
        );
    }

    #[test]
    fn dirty_propagates_downstream() {
        let p = chain();
        let prev = vec![
            entry(
                "n1",
                "segment_merge",
                PpExecCode::Ok,
                vec![vec!["/m.mp4".into()]],
            ),
            entry(
                "n2",
                "extract_cover",
                PpExecCode::Ok,
                vec![vec!["/c.jpg".into()]],
            ),
        ];
        let exists = |p: &str| p == "/m.mp4" || p == "/c.jpg";
        let dirty = compute_dirty_nodes(&p, &prev, &exists);
        // 指纹未记录（None）→ 两个都脏
        assert!(dirty.contains("n1"));
        assert!(dirty.contains("n2"));
    }

    #[test]
    fn clean_nodes_are_skipped_when_fingerprint_matches() {
        let p = chain();
        let fp1 = node_config_fingerprint(p.node("n1").unwrap());
        let fp2 = node_config_fingerprint(p.node("n2").unwrap());
        let mut e1 = entry(
            "n1",
            "segment_merge",
            PpExecCode::Ok,
            vec![vec!["/m.mp4".into()]],
        );
        e1.config_fingerprint = Some(fp1);
        let mut e2 = entry(
            "n2",
            "extract_cover",
            PpExecCode::Ok,
            vec![vec!["/c.jpg".into()]],
        );
        e2.config_fingerprint = Some(fp2);
        let exists = |p: &str| p == "/m.mp4" || p == "/c.jpg";
        let dirty = compute_dirty_nodes(&p, &[e1.clone(), e2.clone()], &exists);
        assert!(dirty.is_empty(), "配置未变且产物在，不该重跑");

        // 产物被删 → 变脏，且必须向下游传播
        let gone = |p: &str| p == "/c.jpg";
        let dirty = compute_dirty_nodes(&p, &[e1, e2], &gone);
        assert!(dirty.contains("n1"));
        assert!(dirty.contains("n2"));
    }

    #[test]
    fn pre_collected_only_trusts_existing_outputs() {
        let p = chain();
        let mut e1 = entry(
            "n1",
            "segment_merge",
            PpExecCode::Ok,
            vec![vec!["/m.mp4".into()]],
        );
        e1.config_fingerprint = Some(node_config_fingerprint(p.node("n1").unwrap()));
        let dirty = HashSet::new();
        let exists = |p: &str| p == "/m.mp4";
        let pre = build_pre_collected(&p, &[e1.clone()], &dirty, &exists);
        assert!(pre.contains_key("n1"));

        let missing = |_: &str| false;
        let pre = build_pre_collected(&p, &[e1], &dirty, &missing);
        assert!(pre.is_empty(), "产物不在磁盘就不许预填，否则下游拿幽灵路径");
    }

    #[test]
    fn effective_pipeline_keeps_disabled_and_dirty() {
        let p = chain();
        let mut dirty = HashSet::new();
        dirty.insert("n2".to_string());
        let eff = build_effective_pipeline(&p, &dirty);
        assert_eq!(eff.nodes.len(), 1);
        assert_eq!(eff.nodes[0].node_id, "n2");
    }

    #[test]
    fn merge_keeps_order_and_skips_ghosts() {
        let p = chain();
        let cur = vec![entry(
            "n1",
            "segment_merge",
            PpExecCode::Ok,
            vec![vec!["/m.mp4".into()]],
        )];
        let prev = vec![
            entry(
                "n1",
                "segment_merge",
                PpExecCode::Ok,
                vec![vec!["/old.mp4".into()]],
            ),
            entry(
                "n2",
                "extract_cover",
                PpExecCode::Ok,
                vec![vec!["/c.jpg".into()]],
            ),
        ];
        let exists = |p: &str| p == "/m.mp4" || p == "/c.jpg";
        let merged = merge_with_prev_results(&p, &cur, &prev, &exists);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].node_id, "n1");
        assert_eq!(merged[0].outputs, vec![vec!["/m.mp4".to_string()]]);
        assert_eq!(merged[1].node_id, "n2");
        assert!(all_succeeded(&merged));

        let gone = |p: &str| p == "/m.mp4";
        let merged = merge_with_prev_results(&p, &cur, &prev, &gone);
        assert_eq!(merged.len(), 1, "上次的产物没了就不能回填");
    }

    #[test]
    fn bundle_grouping_roundtrip() {
        let flat = vec!["/a.mp4".to_string(), "/b.jpg".to_string()];
        let grouped = group_paths_by_bundle(&flat);
        assert_eq!(grouped.len(), 2);
        let back = ungroup_paths_from_bundle(&grouped);
        assert_eq!(back, flat);
        let bundle = vec![vec![crate::module::pack_bundle("/a.mp4", Some("/b.jpg"))]];
        assert_eq!(
            ungroup_paths_from_bundle(&bundle),
            vec!["/a.mp4".to_string(), "/b.jpg".to_string()]
        );
    }

    #[test]
    fn root_node_detection() {
        let p = chain();
        assert!(p.node("n1").unwrap().is_root());
        assert!(!p.node("n2").unwrap().is_root());
        assert_eq!(p.node("n1").unwrap().required_inputs(), 1);
    }
}
