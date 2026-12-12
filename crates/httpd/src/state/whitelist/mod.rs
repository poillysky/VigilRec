//! 单字段更新的白名单入口：路径解析、错误类型、取值 helper 与分派。
//!
//! # 单字段更新为什么必须走白名单
//!
//! 契约里 `PUT /api/config` 的 body 是 `{"field": "...", "value": ...}`。若按
//! 路径反射式地写任意字段，一个 `field=agora.token` 就能覆盖凭据；更糟的是
//! `platforms_cfg.*.password` 会被写成明文并随即出现在日志里。所以这里用
//! **显式白名单**：路径必须逐段匹配已知可变字段，不匹配即
//! [`UpdateError::NotWritable`]。代价是加字段要改代码，收益是「写不进去的
//! 东西」在编译期就定了边界。
//!
//! # 分派顺序
//!
//! [`apply_update`] 按「房间 → 平台 → 告警 → 标量 → 特殊校验 → 域 Profile →
//! 房间整表」固定顺序逐组询问，每组返回 `Some(结果)` 表示已命中。顺序与拆分
//! 前单文件里的 `if` 链一致，保留原来的可读性与错误优先级。

use serde::Deserialize;
use serde_json::Value;
use vigilrec_config::Config;

mod groups;
mod platform;
mod rooms;
mod scalars;

/// 凭据掩码占位符（与 `vigilrec_config::mask::MASK` 同值）。
///
/// 单列一个常量给路由层做「提交体里含掩码就拒绝」的判定：把脱敏后的配置整份
/// 写回去会把真实 token 覆盖成 `***`，之后所有平台都登不上，而错误现场要到
/// 下一次探测才暴露。
pub const MASK_TOKEN: &str = vigilrec_config::mask::MASK;

/// 提交值是否是一次**掩码回写**（前端把脱敏占位符当新值提交）。
///
/// 判据委托给 [`vigilrec_config::mask::is_masked`]：它同时认 `***` 与
/// `ab***yz` 两种形态。单靠 `== MASK_TOKEN` 全等比较会漏掉后者，而前端
/// 密码框里预填的恰恰是后者。
pub fn is_mask_writeback(v: &Value) -> bool {
    match v {
        Value::String(s) => vigilrec_config::mask::is_masked(s),
        _ => false,
    }
}

/// 单字段更新请求体（`04§3.7`）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FieldUpdate {
    /// 字段路径，如 `recorder.interval`、`rooms[2].enabled`、
    /// `platforms_cfg.baoyu.enabled`。
    pub field: String,
    /// 新值。
    pub value: Value,
    /// 乐观锁版本（可选：不带就无条件写）。
    ///
    /// 前端从快照里拿到 `version` 后回传。不带时无法发现「两个人同时改同一
    /// 字段」——后写者静默覆盖先写者。带上是契约默认行为。
    #[serde(default)]
    pub version: Option<u64>,
}

/// 更新错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    /// 路径为空或语法错误。
    #[error("字段路径非法：{0}")]
    BadPath(String),
    /// 路径合法但不在可写白名单内。
    #[error("字段 `{0}` 不允许通过接口修改")]
    NotWritable(String),
    /// 值类型/范围不符。
    #[error("字段 `{field}` 取值非法：{msg}")]
    BadValue {
        /// 字段路径。
        field: String,
        /// 原因。
        msg: String,
    },
    /// 乐观锁冲突。
    #[error("版本冲突：提交 {submitted}，当前 {current}")]
    VersionConflict {
        /// 客户端提交的版本。
        submitted: u64,
        /// 服务端当前版本。
        current: u64,
    },
    /// 落盘失败。
    #[error("保存失败：{0}")]
    Save(String),
}

impl UpdateError {
    /// 稳定的错误码（前端按码分支，不解析文案）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadPath(_) => "config.bad_path",
            Self::NotWritable(_) => "config.not_writable",
            Self::BadValue { .. } => "config.bad_value",
            Self::VersionConflict { .. } => "config.version_conflict",
            Self::Save(_) => "config.save_failed",
        }
    }

    /// HTTP 状态码。
    pub fn status(&self) -> u16 {
        match self {
            Self::BadPath(_) | Self::BadValue { .. } => 400,
            Self::NotWritable(_) => 403,
            Self::VersionConflict { .. } => 409,
            Self::Save(_) => 500,
        }
    }
}

/// 解析后的字段路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldPath {
    /// 段：`(名字, 可选下标)`。
    pub segments: Vec<(String, Option<usize>)>,
}

impl FieldPath {
    /// 解析 `a.b[2].c` 形式。
    ///
    /// 语法刻意收得很窄：只允许 ASCII 标识符、点、方括号与十进制下标。放开通配
    /// （如 `*`）会让「改所有房间」变成一次不可撤销的批量写，而契约里没有回滚。
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(UpdateError::BadPath("路径为空".into()));
        }
        let mut segments = Vec::new();
        for part in raw.split('.') {
            if part.is_empty() {
                return Err(UpdateError::BadPath(format!("`{raw}` 含空段")));
            }
            let (name, index) = match part.split_once('[') {
                None => (part, None),
                Some((name, rest)) => {
                    let inner = rest
                        .strip_suffix(']')
                        .ok_or_else(|| UpdateError::BadPath(format!("`{part}` 方括号未闭合")))?;
                    let idx = inner
                        .parse::<usize>()
                        .map_err(|_| UpdateError::BadPath(format!("`{part}` 下标不是十进制数")))?;
                    (name, Some(idx))
                }
            };
            if name.is_empty() {
                return Err(UpdateError::BadPath(format!("`{part}` 缺少字段名")));
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(UpdateError::BadPath(format!("`{name}` 含非法字符")));
            }
            segments.push((name.to_string(), index));
        }
        Ok(Self { segments })
    }

    /// 是否匹配给定的段序列（每段 `(名字, 是否需要下标)`）。
    ///
    /// 白名单匹配用：`rooms[0].enabled` 命中 `("rooms", true), ("enabled", false)`。
    pub(super) fn matches(&self, pattern: &[(&str, bool)]) -> bool {
        if self.segments.len() != pattern.len() {
            return false;
        }
        self.segments
            .iter()
            .zip(pattern)
            .all(|((name, idx), (want, need_idx))| name == want && idx.is_some() == *need_idx)
    }

    /// 匹配管道阶段参数：`pipeline.stages[<i>].options.<key>`，返回 `(下标, key)`。
    pub(super) fn matches_stage_option(&self) -> Option<(usize, &str)> {
        if self.segments.len() != 4 {
            return None;
        }
        let (n0, i0) = &self.segments[0];
        let (n1, i1) = &self.segments[1];
        let (n2, i2) = &self.segments[2];
        let (n3, i3) = &self.segments[3];
        if n0 != "pipeline"
            || i0.is_some()
            || n1 != "stages"
            || i1.is_none()
            || n2 != "options"
            || i2.is_some()
            || i3.is_some()
        {
            return None;
        }
        Some((i1.unwrap_or(0), n3.as_str()))
    }

    /// 匹配分腿认证：`net.proxy_auth.<leg>.<username|password>`，返回 `(leg, slot)`。
    ///
    /// 单独一个方法而不是复用 [`Self::matches`]：这段路径有四个变体
    /// （三腿 × 两个字段），逐个 `matches` 要写六行几乎相同的分支。
    pub(super) fn matches_proxy_auth(&self) -> Option<(String, String)> {
        if self.segments.len() != 4 {
            return None;
        }
        let names: Vec<&str> = self.segments.iter().map(|(n, _)| n.as_str()).collect();
        if names[0] != "net" || names[1] != "proxy_auth" {
            return None;
        }
        if self.segments.iter().any(|(_, idx)| idx.is_some()) {
            return None;
        }
        let leg = names[2];
        if !matches!(leg, "api" | "cdn" | "browse" | "upload") {
            return None;
        }
        let slot = names[3];
        if !matches!(slot, "username" | "password") {
            return None;
        }
        Some((leg.to_string(), slot.to_string()))
    }

    /// 匹配平台字段：`platforms_cfg.<平台 id>.<字段>`，返回平台 id。
    ///
    /// 平台 id 是**段名**不是下标（`platforms_cfg.baoyu.enabled`），所以不能复用
    /// [`Self::matches`]——那个按「是否需要下标」对齐，会把 `baoyu` 当成缺下标的
    /// 字段名而永远匹配不上。
    pub(super) fn matches_platform(&self, field: &str) -> Option<String> {
        if self.segments.len() != 3 {
            return None;
        }
        let (head, head_idx) = &self.segments[0];
        let (id, id_idx) = &self.segments[1];
        let (tail, tail_idx) = &self.segments[2];
        if head != "platforms_cfg" || head_idx.is_some() {
            return None;
        }
        if tail != field || tail_idx.is_some() {
            return None;
        }
        if id_idx.is_some() {
            return None;
        }
        Some(id.clone())
    }

    /// 匹配 `platforms_cfg.<平台 id>.<字段>` 的任意字段名，返回 `(平台 id, 字段名)`。
    ///
    /// [`Self::matches_platform`] 只认固定字段名；能力矩阵里的字段是**数据**
    /// 不是常量（`douyin.quality`、`agora.app_id`…），新增平台只需改矩阵，
    /// 接入层不该跟着改 match 分支。
    pub(super) fn split_platform_field(&self) -> Option<(String, String)> {
        if self.segments.len() != 3 {
            return None;
        }
        let (head, head_idx) = &self.segments[0];
        let (id, id_idx) = &self.segments[1];
        let (tail, tail_idx) = &self.segments[2];
        if head != "platforms_cfg" || head_idx.is_some() || id_idx.is_some() || tail_idx.is_some() {
            return None;
        }
        Some((id.clone(), tail.clone()))
    }

    /// 原始字符串形式（错误信息与日志用）。
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (i, (name, idx)) in self.segments.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            out.push_str(name);
            if let Some(n) = idx {
                out.push('[');
                out.push_str(&n.to_string());
                out.push(']');
            }
        }
        out
    }
}

/// 取 JSON 值里的布尔。
pub(super) fn as_bool(field: &str, v: &Value) -> Result<bool, UpdateError> {
    v.as_bool().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要布尔值".into(),
    })
}

/// 取 JSON 值里的字符串。
pub(super) fn as_str<'a>(field: &str, v: &'a Value) -> Result<&'a str, UpdateError> {
    v.as_str().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要字符串".into(),
    })
}

/// 取 JSON 值里的整数。
pub(super) fn as_i64(field: &str, v: &Value) -> Result<i64, UpdateError> {
    v.as_i64().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要整数".into(),
    })
}

/// 取非负整数（`0` 表示「沿用内置默认」，故允许 0）。
pub(super) fn as_nonneg_i64(field: &str, v: &Value) -> Result<i64, UpdateError> {
    let n = as_i64(field, v)?;
    if n < 0 {
        return Err(UpdateError::BadValue {
            field: field.to_string(),
            msg: "不得为负".into(),
        });
    }
    Ok(n)
}

/// 取 JSON 值里的浮点（整数也接受）。
pub(super) fn as_f64(field: &str, v: &Value) -> Result<f64, UpdateError> {
    v.as_f64().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要数字".into(),
    })
}

/// 取 JSON 值里的字符串数组。
pub(super) fn as_str_vec(field: &str, v: &Value) -> Result<Vec<String>, UpdateError> {
    let arr = v.as_array().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要字符串数组".into(),
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(
            item.as_str()
                .ok_or_else(|| UpdateError::BadValue {
                    field: field.to_string(),
                    msg: "数组元素必须是字符串".into(),
                })?
                .to_string(),
        );
    }
    Ok(out)
}

/// 字符串取值（转 owned）。
pub(super) fn as_str_owned(field: &str, v: &Value) -> Result<String, UpdateError> {
    Ok(as_str(field, v)?.to_string())
}

/// 把一次单字段更新应用到配置上（**纯函数，不落盘**）。
///
/// 返回 `Ok(true)` 表示确实改动了；`Ok(false)` 表示新值与旧值相同（调用方据此
/// 跳过落盘与广播——每次 PUT 都写一遍磁盘会让 `config.yml` 的 mtime 一直在动，
/// 外部编辑器与文件监听都被惊动）。
pub fn apply_update(
    cfg: &mut Config,
    path: &FieldPath,
    value: &Value,
) -> Result<bool, UpdateError> {
    let field = path.render();

    if let Some(changed) = rooms::apply_room_fields(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = platform::apply_platform_fields(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = groups::apply_alert(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = scalars::apply_scalar_settings(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = groups::apply_special_fields(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = groups::apply_profiles(cfg, path, &field, value)? {
        return Ok(changed);
    }
    if let Some(changed) = rooms::apply_whole_rooms(cfg, path, &field, value)? {
        return Ok(changed);
    }

    Err(UpdateError::NotWritable(field))
}
