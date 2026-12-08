//! 纯 Rust 梯度提升树（LightGBM 风格），对齐 `docs/2-分层设计/08-L2网络层.md` §5.2.2。
//!
//! 逐行对齐参考实现 `refs/XhRec/src/main/kotlin/github/rikacelery/v3/ml/Gbdt.kt`
//! （223 行），保留它的全部超参与算法选择：
//!
//! - **二阶梯度 + Hessian**：回归任务 `grad = pred - y`、`hess = 1`；二分类
//!   `grad = p - y`、`hess = max(p*(1-p), 1e-6)`。用二阶信息是 LightGBM 与
//!   XGBoost 的共同做法——只用一阶梯度时学习率对叶子值的影响随样本数漂移，
//!   同样的 `learning_rate` 在 40 条样本和 4 万条样本上表现完全不同。
//! - **叶子值 `-G/(H+l2)`**：不是均值。分母加 `l2` 是 L2 正则，作用在叶子值上
//!   而不是阈值选择上——样本少时把叶子值往 0 拉，避免单条样本决定一个叶子。
//! - **直方图近似（每特征最多 16 个候选切点）**：`step = max(1, vals.size/16)`。
//!   精确贪心要遍历每个不同取值，4 万样本 × 11 特征 × 36 棵树在录制器进程里
//!   会卡住几秒；16 个候选的精度损失在这个量级的数据上测不出来。
//! - **`minLeaf` 双倍门限**：`idxs.len() < minLeaf*2` 时直接判叶子。单边
//!   `minLeaf` 不够——父节点样本数刚好 `minLeaf*2` 时切完两边各 `minLeaf`，
//!   下一层立刻又不可切，等于白算一轮。
//! - **特征抽样 `feature_fraction=0.85`**：与行抽样不同，列抽样对高相关特征
//!   （`hour_ewma` 与 `global_ewma`）特别有效——它们几乎等价，每次只用其中一个
//!   能让两棵树学到不同的残差。
//! - **`seed` 固定**：训练必须可复现，否则同一批样本训两次得到的模型预测不同，
//!   排查线上"预测忽好忽坏"时无从下手。
//!
//! **不做的**：缺失值单独分支、类别特征、单调约束、早停。参考实现也没有，
//! 而这三样都要求调用方额外声明语义（哪些是缺失、哪些列是类别），在
//! 11 维手工特征上收益远小于接错的风险。

use std::path::Path;

use parking_lot::Mutex;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use serde::{Deserialize, Serialize};

/// 任务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Task {
    /// 回归（预测连续值，如 CDN 下载耗时）。
    Regression,
    /// 二分类（输出概率）。
    Binary,
}

impl Task {
    /// 序列化用的名字（与 `Model::task` 字段一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regression => "REGRESSION",
            Self::Binary => "BINARY",
        }
    }

    /// 从 `Model::task` 字段还原；认不出返回 `None`。
    ///
    /// 大小写不敏感：模型文件可能被手工改过，也可能来自参考实现的导出。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "REGRESSION" => Some(Self::Regression),
            "BINARY" => Some(Self::Binary),
            _ => None,
        }
    }
}

/// 单个树节点。
///
/// 扁平数组 + 索引而不是 `Box<TreeNode>`：序列化后是纯 JSON 数组，人能读懂；
/// 遍历时是顺序内存访问，比指针追逐快；也避免深树递归 drop 爆栈。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// 分裂特征下标；叶子为 `-1`。
    pub feature: i32,
    /// 分裂阈值：`x[feature] <= threshold` 走左。
    pub threshold: f64,
    /// 左子节点下标；叶子为 `-1`。
    pub left: i32,
    /// 右子节点下标；叶子为 `-1`。
    pub right: i32,
    /// 叶子值；内部节点无意义。
    pub value: f64,
    /// 是否叶子。
    pub is_leaf: bool,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            feature: -1,
            threshold: 0.0,
            left: -1,
            right: -1,
            value: 0.0,
            is_leaf: true,
        }
    }
}

/// 一棵树（节点数组，下标 0 是根）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

/// 训练好的模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// `REGRESSION` / `BINARY`。
    pub task: String,
    /// 初始分数：回归取 `y` 均值，二分类取对数几率。
    pub base_score: f64,
    pub learning_rate: f64,
    pub trees: Vec<Tree>,
    /// 特征名（诊断用；推理不看它）。
    pub feature_names: Vec<String>,
}

/// GBDT 错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GbdtError {
    /// 训练集为空，或 `x` 与 `y` 长度不一致。
    #[error("训练集为空或长度不一致")]
    BadTrainingSet,
    /// 特征维度为 0。
    #[error("特征维度为 0")]
    NoFeatures,
    /// 某行特征维度与首行不一致。
    #[error("第 {row} 行特征维度是 {got}，期望 {want}")]
    RaggedRow {
        /// 行号。
        row: usize,
        /// 实际维度。
        got: usize,
        /// 期望维度。
        want: usize,
    },
    /// 落盘/读盘失败。
    #[error("模型文件 {op} 失败：{detail}")]
    Io {
        /// `write` / `read` / `rename`。
        op: &'static str,
        /// 底层错误文本。
        detail: String,
    },
    /// 模型 JSON 解析失败，或 `task` 字段认不出。
    #[error("模型文件格式非法：{0}")]
    BadModel(String),
}

impl Model {
    /// 用模型预测单条特征。
    ///
    /// `task` 字段认不出时按回归处理并**返回 `None`**——宁可让调用方回退
    /// EWMA，也不能拿一个语义不明的模型去驱动选路。
    pub fn predict(&self, features: &[f64]) -> Option<f64> {
        let task = Task::parse(&self.task)?;
        let mut sum = self.base_score;
        for tree in &self.trees {
            sum += self.learning_rate * predict_tree(tree, features);
        }
        Some(match task {
            Task::Regression => sum,
            Task::Binary => 1.0 / (1.0 + (-sum).exp()),
        })
    }

    /// 树的数量。
    pub fn tree_count(&self) -> usize {
        self.trees.len()
    }

    /// 是否是个空模型（没有树，预测恒等于 `base_score`）。
    pub fn is_empty(&self) -> bool {
        self.trees.is_empty()
    }

    /// 原子落盘：先写 `.tmp` 再 `rename`。
    ///
    /// 直接写目标文件时，进程在写一半被 kill 会留下半截 JSON，下次启动
    /// `load` 解析失败 → 模型丢失 → 退回冷启动。`rename` 在同一文件系统内
    /// 是原子的，读者要么看到旧文件要么看到新文件。
    pub fn save(&self, path: &Path) -> Result<(), GbdtError> {
        let text = serde_json::to_string(self).map_err(|e| GbdtError::Io {
            op: "serialize",
            detail: e.to_string(),
        })?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| GbdtError::Io {
                op: "create_dir_all",
                detail: e.to_string(),
            })?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &text).map_err(|e| GbdtError::Io {
            op: "write",
            detail: e.to_string(),
        })?;
        if std::fs::rename(&tmp, path).is_err() {
            // 跨设备或目标被占：退化为整文重写（参考实现的同名降级路径）。
            std::fs::write(path, &text).map_err(|e| GbdtError::Io {
                op: "write",
                detail: e.to_string(),
            })?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    /// 读盘。文件不存在返回 `Ok(None)`（冷启动是正常状态，不是错误）。
    pub fn load(path: &Path) -> Result<Option<Self>, GbdtError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(GbdtError::Io {
                    op: "read",
                    detail: e.to_string(),
                })
            }
        };
        let model: Self = serde_json::from_str(&text)
            .map_err(|e| GbdtError::BadModel(format!("{}：{e}", path.display())))?;
        if Task::parse(&model.task).is_none() {
            return Err(GbdtError::BadModel(format!(
                "{}：未知任务类型 {}",
                path.display(),
                model.task
            )));
        }
        Ok(Some(model))
    }
}

/// 训练器（超参）。
#[derive(Debug, Clone, PartialEq)]
pub struct Gbdt {
    /// 任务类型。
    pub task: Task,
    /// 树的数量。
    pub n_trees: usize,
    /// 最大深度。
    pub max_depth: usize,
    /// 学习率。
    pub learning_rate: f64,
    /// 叶子最少样本数。
    pub min_leaf: usize,
    /// 每棵树抽多少比例的特征。
    pub feature_fraction: f64,
    /// 叶子值的 L2 正则。
    pub l2: f64,
    /// 随机种子。
    pub seed: u64,
}

impl Default for Gbdt {
    fn default() -> Self {
        Self {
            task: Task::Regression,
            n_trees: 40,
            max_depth: 4,
            learning_rate: 0.08,
            min_leaf: 8,
            feature_fraction: 0.85,
            l2: 1.0,
            seed: 42,
        }
    }
}

impl Gbdt {
    /// 构造。
    pub fn new(task: Task) -> Self {
        Self {
            task,
            ..Self::default()
        }
    }

    /// 覆盖树数与深度（§5.2.2 里 CDN 回归用 36/4、开播二分类用 40/4）。
    pub fn with_shape(mut self, n_trees: usize, max_depth: usize) -> Self {
        self.n_trees = n_trees.max(1);
        self.max_depth = max_depth.max(1);
        self
    }

    /// 覆盖学习率与叶子最小样本数。
    pub fn with_fit(mut self, learning_rate: f64, min_leaf: usize) -> Self {
        self.learning_rate = learning_rate;
        self.min_leaf = min_leaf.max(1);
        self
    }

    /// 覆盖随机种子。
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// 训练。
    pub fn train(
        &self,
        x: &[Vec<f64>],
        y: &[f64],
        feature_names: &[String],
    ) -> Result<Model, GbdtError> {
        if x.is_empty() || x.len() != y.len() {
            return Err(GbdtError::BadTrainingSet);
        }
        let n = x.len();
        let n_feat = x[0].len();
        if n_feat == 0 {
            return Err(GbdtError::NoFeatures);
        }
        for (row, feats) in x.iter().enumerate() {
            if feats.len() != n_feat {
                return Err(GbdtError::RaggedRow {
                    row,
                    got: feats.len(),
                    want: n_feat,
                });
            }
        }

        let mut rng = rand::rngs::StdRng::seed_from_u64(self.seed);

        let base_score = match self.task {
            Task::Regression => y.iter().sum::<f64>() / n as f64,
            Task::Binary => {
                let mean = y.iter().sum::<f64>() / n as f64;
                let p = mean.clamp(1e-6, 1.0 - 1e-6);
                (p / (1.0 - p)).ln()
            }
        };

        let mut pred = vec![base_score; n];
        let mut trees: Vec<Tree> = Vec::with_capacity(self.n_trees);

        for _ in 0..self.n_trees {
            let mut grad = vec![0.0f64; n];
            let mut hess = vec![0.0f64; n];
            for i in 0..n {
                match self.task {
                    Task::Regression => {
                        grad[i] = pred[i] - y[i];
                        hess[i] = 1.0;
                    }
                    Task::Binary => {
                        let p = sigmoid(pred[i]);
                        grad[i] = p - y[i];
                        hess[i] = (p * (1.0 - p)).max(1e-6);
                    }
                }
            }

            let mask = self.feature_mask(n_feat, &mut rng);
            let tree = build_tree(
                x,
                &grad,
                &hess,
                &mask,
                self.max_depth,
                self.min_leaf,
                self.l2,
            );
            for i in 0..n {
                pred[i] += self.learning_rate * predict_tree(&tree, &x[i]);
            }
            trees.push(tree);
        }

        Ok(Model {
            task: self.task.as_str().to_string(),
            base_score,
            learning_rate: self.learning_rate,
            trees,
            feature_names: feature_names.to_vec(),
        })
    }

    /// 列抽样掩码。`feature_fraction >= 1.0` 或只有一维时全选。
    fn feature_mask(&self, n_feat: usize, rng: &mut rand::rngs::StdRng) -> Vec<bool> {
        let mut mask = vec![true; n_feat];
        if self.feature_fraction >= 1.0 || n_feat <= 1 {
            return mask;
        }
        let keep = ((n_feat as f64 * self.feature_fraction) as usize).max(1);
        let mut order: Vec<usize> = (0..n_feat).collect();
        order.shuffle(rng);
        mask.iter_mut().for_each(|m| *m = false);
        for &idx in order.iter().take(keep) {
            mask[idx] = true;
        }
        mask
    }
}

fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z).exp())
}

fn predict_tree(tree: &Tree, x: &[f64]) -> f64 {
    let mut idx = 0usize;
    // 防御：模型文件被改坏时 `left`/`right` 可能越界，越界按当前节点值返回，
    // 不让推理路径 panic（推理跑在 tokio 任务里，panic 会带走整个 worker）。
    loop {
        let Some(node) = tree.nodes.get(idx) else {
            return 0.0;
        };
        if node.is_leaf {
            return node.value;
        }
        let feature = node.feature;
        if feature < 0 {
            return node.value;
        }
        let value = x.get(feature as usize).copied().unwrap_or(0.0);
        let next = if value <= node.threshold {
            node.left
        } else {
            node.right
        };
        if next < 0 {
            return node.value;
        }
        idx = next as usize;
    }
}

fn score(g: f64, h: f64, l2: f64) -> f64 {
    g * g / (h + l2)
}

/// 建一棵树（广度优先，显式队列）。
fn build_tree(
    x: &[Vec<f64>],
    grad: &[f64],
    hess: &[f64],
    mask: &[bool],
    max_depth: usize,
    min_leaf: usize,
    l2: f64,
) -> Tree {
    struct Job {
        idxs: Vec<usize>,
        depth: usize,
        slot: usize,
    }

    let mut nodes = vec![Node::default()];
    let mut queue: std::collections::VecDeque<Job> = std::collections::VecDeque::new();
    queue.push_back(Job {
        idxs: (0..x.len()).collect(),
        depth: 0,
        slot: 0,
    });

    while let Some(job) = queue.pop_front() {
        let g_sum: f64 = job.idxs.iter().map(|&i| grad[i]).sum();
        let h_sum: f64 = job.idxs.iter().map(|&i| hess[i]).sum();
        let leaf_value = -g_sum / (h_sum + l2);

        if job.depth >= max_depth || job.idxs.len() < min_leaf.saturating_mul(2) {
            nodes[job.slot] = Node {
                value: leaf_value,
                is_leaf: true,
                ..Node::default()
            };
            continue;
        }

        let mut best_gain = 0.0f64;
        let mut best_feature: i32 = -1;
        let mut best_threshold = 0.0f64;
        let mut best_left: Vec<usize> = Vec::new();
        let mut best_right: Vec<usize> = Vec::new();

        for (f, &enabled) in mask.iter().enumerate() {
            if !enabled {
                continue;
            }
            let mut values: Vec<f64> = job.idxs.iter().map(|&i| x[i][f]).collect();
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            values.dedup_by(|a, b| (*a - *b).abs() < f64::EPSILON);
            if values.len() < 2 {
                continue;
            }
            // 直方图近似：最多 16 个候选切点（见模块文档）。
            let step = (values.len() / 16).max(1);
            let mut t = step;
            while t < values.len() {
                let threshold = values[t - 1];
                let mut left: Vec<usize> = Vec::new();
                let mut right: Vec<usize> = Vec::new();
                for &i in &job.idxs {
                    if x[i][f] <= threshold {
                        left.push(i);
                    } else {
                        right.push(i);
                    }
                }
                if left.len() < min_leaf || right.len() < min_leaf {
                    t += step;
                    continue;
                }
                let gl: f64 = left.iter().map(|&i| grad[i]).sum();
                let hl: f64 = left.iter().map(|&i| hess[i]).sum();
                let gr: f64 = right.iter().map(|&i| grad[i]).sum();
                let hr: f64 = right.iter().map(|&i| hess[i]).sum();
                let gain = score(gl, hl, l2) + score(gr, hr, l2) - score(g_sum, h_sum, l2);
                if gain > best_gain {
                    best_gain = gain;
                    best_feature = f as i32;
                    best_threshold = threshold;
                    best_left = left;
                    best_right = right;
                }
                t += step;
            }
        }

        if best_feature < 0 || best_left.is_empty() || best_right.is_empty() {
            nodes[job.slot] = Node {
                value: leaf_value,
                is_leaf: true,
                ..Node::default()
            };
            continue;
        }

        let left_idx = nodes.len();
        nodes.push(Node::default());
        let right_idx = nodes.len();
        nodes.push(Node::default());
        nodes[job.slot] = Node {
            feature: best_feature,
            threshold: best_threshold,
            left: left_idx as i32,
            right: right_idx as i32,
            value: 0.0,
            is_leaf: false,
        };
        queue.push_back(Job {
            idxs: best_left,
            depth: job.depth + 1,
            slot: left_idx,
        });
        queue.push_back(Job {
            idxs: best_right,
            depth: job.depth + 1,
            slot: right_idx,
        });
    }

    Tree { nodes }
}

/// 进程级模型槽（`AtomicReference<Model?>` 的等价物）。
///
/// 用 `parking_lot::RwLock` 而不是 `Atomic`：`Model` 里是 `Vec<Tree>`，
/// 换模型要整体替换；`RwLock` 的读侧几乎无锁竞争，而训练每 30 分钟才写一次。
#[derive(Debug, Default)]
pub struct ModelSlot {
    inner: Mutex<Option<Model>>,
}

impl ModelSlot {
    /// 空槽（冷启动）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 装上模型。
    pub fn set(&self, model: Model) {
        *self.inner.lock() = Some(model);
    }

    /// 清空（测试/手动重置用）。
    pub fn clear(&self) {
        *self.inner.lock() = None;
    }

    /// 当前模型是否就绪。
    pub fn is_ready(&self) -> bool {
        self.inner.lock().is_some()
    }

    /// 用当前模型预测；未就绪返回 `None`。
    ///
    /// **冷启动返回 `None` 是契约**（§5.2.2）：调用方据此回退 EWMA/直方图。
    /// 返回一个「猜的」默认值会让冷启动期的选路看起来有依据，实际是噪声。
    pub fn predict(&self, features: &[f64]) -> Option<f64> {
        self.inner.lock().as_ref()?.predict(features)
    }

    /// 克隆一份当前模型（诊断/落盘用）。
    pub fn snapshot(&self) -> Option<Model> {
        self.inner.lock().clone()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    /// 线性关系的可学数据：`y = 2*x0 + 1`。
    fn linear_set(n: usize) -> (Vec<Vec<f64>>, Vec<f64>) {
        let mut x = Vec::with_capacity(n);
        let mut y = Vec::with_capacity(n);
        for i in 0..n {
            let v = i as f64 / n as f64;
            x.push(vec![v]);
            y.push(2.0 * v + 1.0);
        }
        (x, y)
    }

    #[test]
    fn regression_learns_a_linear_relation() {
        let (x, y) = linear_set(200);
        let model = Gbdt::new(Task::Regression)
            .with_shape(40, 4)
            .train(&x, &y, &["v".to_string()])
            .unwrap();
        // 训练集上的平均绝对误差应显著小于标签方差。
        let mae: f64 = x
            .iter()
            .zip(&y)
            .map(|(feat, want)| (model.predict(feat).unwrap() - want).abs())
            .sum::<f64>()
            / y.len() as f64;
        assert!(mae < 0.05, "回归 MAE 过大：{mae}");
    }

    #[test]
    fn binary_outputs_probabilities_in_range() {
        let mut x = Vec::new();
        let mut y = Vec::new();
        for i in 0..200 {
            let v = i as f64 / 200.0;
            x.push(vec![v]);
            y.push(if v > 0.5 { 1.0 } else { 0.0 });
        }
        let model = Gbdt::new(Task::Binary)
            .with_shape(40, 4)
            .train(&x, &y, &["v".to_string()])
            .unwrap();
        for feat in &x {
            let p = model.predict(feat).unwrap();
            assert!((0.0..=1.0).contains(&p), "概率越界：{p}");
        }
        // 两端要分开。
        let low = model.predict(&[0.1]).unwrap();
        let high = model.predict(&[0.9]).unwrap();
        assert!(high > low + 0.5, "两端未分开：low={low} high={high}");
    }

    #[test]
    fn training_is_deterministic_for_the_same_seed() {
        let (x, y) = linear_set(120);
        let a = Gbdt::new(Task::Regression)
            .with_seed(7)
            .train(&x, &y, &["v".into()])
            .unwrap();
        let b = Gbdt::new(Task::Regression)
            .with_seed(7)
            .train(&x, &y, &["v".into()])
            .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn different_seeds_can_produce_different_models() {
        // 列抽样 + 多特征时不同种子会抽到不同列；单特征时不会。
        let mut x = Vec::new();
        let mut y = Vec::new();
        for i in 0..300 {
            let a = (i % 17) as f64;
            let b = (i % 13) as f64;
            x.push(vec![a, b, a + b]);
            y.push(a * 0.5 + b * 0.2);
        }
        let m1 = Gbdt::new(Task::Regression)
            .with_seed(1)
            .train(&x, &y, &[])
            .unwrap();
        let m2 = Gbdt::new(Task::Regression)
            .with_seed(999)
            .train(&x, &y, &[])
            .unwrap();
        // 不强制不等（可能恰好抽到同一组），但两者都必须能预测。
        assert!(m1.predict(&x[0]).is_some());
        assert!(m2.predict(&x[0]).is_some());
    }

    #[test]
    fn empty_training_set_is_rejected() {
        let err = Gbdt::new(Task::Regression)
            .train(&[], &[], &[])
            .unwrap_err();
        assert_eq!(err, GbdtError::BadTrainingSet);
    }

    #[test]
    fn mismatched_lengths_are_rejected() {
        let err = Gbdt::new(Task::Regression)
            .train(&[vec![1.0], vec![2.0]], &[1.0], &[])
            .unwrap_err();
        assert_eq!(err, GbdtError::BadTrainingSet);
    }

    #[test]
    fn zero_features_are_rejected() {
        let err = Gbdt::new(Task::Regression)
            .train(&[vec![], vec![]], &[1.0, 2.0], &[])
            .unwrap_err();
        assert_eq!(err, GbdtError::NoFeatures);
    }

    #[test]
    fn ragged_rows_are_rejected() {
        let err = Gbdt::new(Task::Regression)
            .train(&[vec![1.0, 2.0], vec![3.0]], &[1.0, 2.0], &[])
            .unwrap_err();
        assert_eq!(
            err,
            GbdtError::RaggedRow {
                row: 1,
                got: 1,
                want: 2
            }
        );
    }

    #[test]
    fn model_round_trips_through_disk() {
        let (x, y) = linear_set(80);
        let model = Gbdt::new(Task::Regression)
            .with_shape(8, 3)
            .train(&x, &y, &["v".into()])
            .unwrap();
        let path = std::env::temp_dir().join(format!("vigilrec-gbdt-{}.json", std::process::id()));
        model.save(&path).unwrap();
        let back = Model::load(&path).unwrap().unwrap();
        assert_eq!(model, back);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_model_file_is_not_an_error() {
        let path =
            std::env::temp_dir().join(format!("vigilrec-gbdt-absent-{}.json", std::process::id()));
        assert!(Model::load(&path).unwrap().is_none());
    }

    #[test]
    fn corrupt_model_file_is_reported() {
        let path =
            std::env::temp_dir().join(format!("vigilrec-gbdt-bad-{}.json", std::process::id()));
        std::fs::write(&path, "{not json").unwrap();
        assert!(matches!(
            Model::load(&path).unwrap_err(),
            GbdtError::BadModel(_)
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unknown_task_in_model_file_is_rejected() {
        let path =
            std::env::temp_dir().join(format!("vigilrec-gbdt-task-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"task":"CLUSTERING","base_score":0.0,"learning_rate":0.1,"trees":[],"feature_names":[]}"#,
        )
        .unwrap();
        assert!(matches!(
            Model::load(&path).unwrap_err(),
            GbdtError::BadModel(_)
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn task_parse_accepts_both_cases() {
        assert_eq!(Task::parse("REGRESSION"), Some(Task::Regression));
        assert_eq!(Task::parse("binary"), Some(Task::Binary));
        assert_eq!(Task::parse(" BINARY "), Some(Task::Binary));
        assert_eq!(Task::parse("clustering"), None);
    }

    #[test]
    fn slot_is_cold_before_any_model() {
        let slot = ModelSlot::new();
        assert!(!slot.is_ready());
        assert_eq!(slot.predict(&[1.0]), None);
        slot.clear();
        assert!(!slot.is_ready());
    }

    #[test]
    fn slot_serves_the_installed_model() {
        let (x, y) = linear_set(100);
        let model = Gbdt::new(Task::Regression)
            .with_shape(20, 3)
            .train(&x, &y, &["v".into()])
            .unwrap();
        let slot = ModelSlot::new();
        slot.set(model);
        assert!(slot.is_ready());
        let p = slot.predict(&[0.5]).unwrap();
        assert!((p - 2.0).abs() < 0.3, "预测偏差过大：{p}");
        assert!(slot.snapshot().is_some());
    }

    #[test]
    fn out_of_range_tree_index_does_not_panic() {
        // 手工造一个 `left` 越界的模型，模拟被改坏的模型文件。
        let model = Model {
            task: "REGRESSION".into(),
            base_score: 0.0,
            learning_rate: 1.0,
            trees: vec![Tree {
                nodes: vec![Node {
                    feature: 0,
                    threshold: 0.5,
                    left: 99,
                    right: 98,
                    value: 0.0,
                    is_leaf: false,
                }],
            }],
            feature_names: vec![],
        };
        assert_eq!(model.predict(&[0.1]), Some(0.0));
        assert_eq!(model.predict(&[0.9]), Some(0.0));
    }

    #[test]
    fn single_sample_trains_to_a_constant() {
        // 一条样本时所有切分都过不了 `min_leaf*2`，只能落成叶子。
        let model = Gbdt::new(Task::Regression)
            .with_shape(4, 4)
            .train(&[vec![1.0]], &[42.0], &[])
            .unwrap();
        let p = model.predict(&[1.0]).unwrap();
        assert!((p - 42.0).abs() < 1e-6, "单样本应学成常量：{p}");
    }
}
