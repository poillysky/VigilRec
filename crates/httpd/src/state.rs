//! 应用状态快照 + 单字段原子更新（`docs/2-分层设计/16-L7接入层.md` §12.3/§12.5、
//! `docs/1-架构/04-数据模型与API契约.md` §3.7，台账 L7-3/L7-4）。
//!
//! # 四个切片是「视图」，不是第二份真相
//!
//! 16§12.5 说「四个 JSON：settings / streamers / mouflon_keys / pipeline」，
//! 04§1 说「`app_state` 四份 JSON（rooms/platforms/settings/events）」。两份文档
//! 口径不一致，这里按**项目红线 4** 定夺：唯一配置文件是仓库根 `config.yml`，
//! 字段与旧 `refs/girlcams/app/config.yml` 1:1。
//!
//! 于是四个切片只能是 `config.yml`（+ 运行态 + 事件缓冲）的**只读投影**，
//! 给 `/api/app_state` 与 SSE 首帧用。若真把它们当独立存储，同一份「房间列表」
//! 会有两个写入口：用户改 `config.yml` 后 JSON 里还是旧的，下次启动谁赢取决于
//! 加载顺序——这正是「配置漂移」事故的成因。
//!
//! 需要改配置一律走 [`ConfigEditor`]：它改的是 `Config`，落盘由
//! `vigilrec_config::save`（原子写）负责，投影下次自然跟着变。
//!
//! # 单字段更新为什么必须走白名单
//!
//! 契约里 `PUT /api/config` 的 body 是 `{"field": "...", "value": ...}`。若按
//! 路径反射式地写任意字段，一个 `field=agora.token` 就能覆盖凭据；更糟的是
//! `platforms_cfg.*.password` 会被写成明文并随即出现在日志里。所以这里用
//! **显式白名单**：路径必须逐段匹配已知可变字段，不匹配即
//! [`UpdateError::NotWritable`]。代价是加字段要改代码，收益是「写不进去的
//! 东西」在编译期就定了边界。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vigilrec_config::store::ConfigStore;
use vigilrec_config::Config;

use crate::events::{BusEvent, EventBus, VersionGuard};

/// 快照切片名（`app_state` 的四个键）。
pub const SLICE_ROOMS: &str = "rooms";
/// 平台切片名。
pub const SLICE_PLATFORMS: &str = "platforms";
/// 设置切片名。
pub const SLICE_SETTINGS: &str = "settings";
/// 事件切片名。
pub const SLICE_EVENTS: &str = "events";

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

/// 首帧快照里携带的事件条数上限。
///
/// 不能把所有缓冲都塞进首帧：SSE 首帧要在一个响应里推完，事件缓冲 1024 条
/// 在慢链路上会拖到浏览器超时。历史事件交给 `GET /api/events?after=`。
pub const SNAPSHOT_EVENT_LIMIT: usize = 50;

/// 前端可见的平台项（**不含任何凭据字段**）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlatformView {
    /// 平台 id。
    pub id: String,
    /// 是否启用。
    pub enabled: bool,
    /// 是否走代理。
    pub use_proxy: bool,
    /// 是否已配置凭据（**只给布尔，不给值**）。
    pub has_credential: bool,
    /// 偏好编码。
    pub preferred_codec: String,
}

impl PlatformView {
    /// 从配置构造；`has_credential` 判据是「用户名/密码/cookie 任一非空」。
    pub fn from_config(id: &str, cfg: &vigilrec_config::PlatformConfig) -> Self {
        Self {
            id: id.to_string(),
            enabled: cfg.enabled,
            use_proxy: cfg.use_proxy,
            has_credential: !cfg.username.trim().is_empty()
                || !cfg.password.trim().is_empty()
                || !cfg.cookie.trim().is_empty(),
            preferred_codec: cfg.preferred_codec.clone(),
        }
    }
}

/// 前端可见的房间项（`config.yml` 的 `rooms[]` 原样 + 运行态另推）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomView {
    /// 平台。
    pub platform: String,
    /// 直播地址。
    pub url: String,
    /// 显示名。
    pub name: String,
    /// 是否启用（`None` 视为启用）。
    pub enabled: bool,
    /// 是否重要房间。
    pub important: bool,
    /// 域 Profile（空 = 内置 default）。
    pub profile: String,
}

impl RoomView {
    /// 从 `RoomConfig` 构造。
    pub fn from_config(cfg: &vigilrec_config::RoomConfig) -> Self {
        Self {
            platform: cfg.platform.clone(),
            url: cfg.url.clone(),
            name: cfg.name.clone(),
            enabled: cfg.is_enabled(),
            important: cfg.important,
            profile: cfg.profile.clone().unwrap_or_default(),
        }
    }
}

/// 首帧全量快照（SSE `snapshot` 事件的 `payload`，也是 `GET /api/app_state` 的响应）。
///
/// # 为什么这里不叫 `version`
///
/// 这份结构会同时出现在**两条通道**上：SSE 首帧的 `payload`，以及
/// `GET /api/app_state` 的响应体。两条通道的版本语义完全不同：
///
/// - SSE 帧外层 `VersionedFrame::version` 是**帧号**（`next_frame_version()`），
///   只用于前端丢弃过期帧；
/// - `PUT /api/config` 要回传的是**乐观锁号**（`config.version()`），不符就 409。
///
/// 早期版本这个字段叫 `version`，于是同一个名字在两条通道上装了两个数
/// （帧号 1565 vs 锁号 0）。前端只能存一个 `version` ref，SSE 首帧把锁号顶掉，
/// 用户点保存就必然 `config.version_conflict`——永远存不进去。
///
/// 现在字段名固定为 `config_version`，**无论从哪条通道来都只装乐观锁号**；
/// 帧号只出现在 SSE 帧外层，两者不再有机会混淆。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSnapshot {
    /// 房间列表。
    pub rooms: Vec<RoomView>,
    /// 平台列表。
    pub platforms: Vec<PlatformView>,
    /// 设置（**已脱敏**）。
    pub settings: Value,
    /// 最近事件。
    pub events: Vec<BusEvent>,
    /// 配置乐观锁号（`config.version()`）。写接口要原样回传这个数。
    pub config_version: u64,
}

/// 从 `Config` + 事件缓冲构造快照。
///
/// `config_version` 一律传 `config.version()`（乐观锁号），**不要**传帧号：
/// 帧号属于 SSE 外层包装，见 [`AppSnapshot`] 的说明。
///
/// `settings` 用 `cfg.masked()` 序列化——`/api/app_state` 与首帧都会到浏览器，
/// 未脱敏的 `agora.token` 会出现在 DevTools 的网络面板里，等于把凭据写到用户
/// 机器的磁盘缓存上（红线 5）。
pub fn build_snapshot(cfg: &Config, bus: Option<&EventBus>, config_version: u64) -> AppSnapshot {
    let mut platforms: Vec<PlatformView> = cfg
        .platforms_cfg
        .iter()
        .map(|(id, p)| PlatformView::from_config(id, p))
        .collect();
    platforms.sort_by(|a, b| a.id.cmp(&b.id));
    let rooms: Vec<RoomView> = cfg.rooms.iter().map(RoomView::from_config).collect();
    let settings = serde_json::to_value(cfg.masked()).unwrap_or(Value::Null);
    let events = bus
        .map(|b| b.recent(SNAPSHOT_EVENT_LIMIT))
        .unwrap_or_default();
    AppSnapshot {
        rooms,
        platforms,
        settings,
        events,
        config_version,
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
    fn matches(&self, pattern: &[(&str, bool)]) -> bool {
        if self.segments.len() != pattern.len() {
            return false;
        }
        self.segments
            .iter()
            .zip(pattern)
            .all(|((name, idx), (want, need_idx))| name == want && idx.is_some() == *need_idx)
    }

    /// 匹配管道阶段参数：`pipeline.stages[<i>].options.<key>`，返回 `(下标, key)`。
    fn matches_stage_option(&self) -> Option<(usize, &str)> {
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
    fn matches_proxy_auth(&self) -> Option<(String, String)> {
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
    fn matches_platform(&self, field: &str) -> Option<String> {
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
    fn split_platform_field(&self) -> Option<(String, String)> {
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

/// 取（必要时创建）某个平台的配置条目。
///
/// 出厂 `config.yml` 的 `platforms_cfg` 是空表，用户第一次在界面上开平台时
/// 条目还不存在。**只有能力矩阵登记过的平台才允许创建**——矩阵是平台集合的
/// 唯一权威，放开任意 key 等于让前端凭一次 PUT 往配置里塞 `mouflon_keys`
/// 之类的内部开关。
fn platform_mut<'a>(
    cfg: &'a mut vigilrec_config::Config,
    id: &str,
    field: &str,
) -> Result<&'a mut vigilrec_config::PlatformConfig, UpdateError> {
    if !cfg.platforms_cfg.contains_key(id) {
        if vigilrec_sources::capability::find(id).is_none() {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("未知平台 `{id}`"),
            });
        }
        cfg.platforms_cfg
            .insert(id.to_string(), vigilrec_config::PlatformConfig::default());
    }
    cfg.platforms_cfg
        .get_mut(id)
        .ok_or_else(|| UpdateError::BadValue {
            field: field.to_string(),
            msg: format!("未知平台 `{id}`"),
        })
}

/// 取 JSON 值里的布尔。
fn as_bool(field: &str, v: &Value) -> Result<bool, UpdateError> {
    v.as_bool().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要布尔值".into(),
    })
}

/// 取 JSON 值里的字符串。
fn as_str<'a>(field: &str, v: &'a Value) -> Result<&'a str, UpdateError> {
    v.as_str().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要字符串".into(),
    })
}

/// 取 JSON 值里的整数。
fn as_i64(field: &str, v: &Value) -> Result<i64, UpdateError> {
    v.as_i64().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要整数".into(),
    })
}

/// 取非负整数（`0` 表示「沿用内置默认」，故允许 0）。
fn as_nonneg_i64(field: &str, v: &Value) -> Result<i64, UpdateError> {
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
fn as_f64(field: &str, v: &Value) -> Result<f64, UpdateError> {
    v.as_f64().ok_or_else(|| UpdateError::BadValue {
        field: field.to_string(),
        msg: "需要数字".into(),
    })
}

/// 取 JSON 值里的字符串数组。
fn as_str_vec(field: &str, v: &Value) -> Result<Vec<String>, UpdateError> {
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

    // ── 房间 ─────────────────────────────────────────────
    if path.matches(&[("rooms", true), ("enabled", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_bool(&field, value)?;
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.is_enabled();
        room.enabled = Some(want);
        return Ok(old != want);
    }
    if path.matches(&[("rooms", true), ("important", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_bool(&field, value)?;
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.important;
        room.important = want;
        return Ok(old != want);
    }
    if path.matches(&[("rooms", true), ("name", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_str(&field, value)?.to_string();
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = std::mem::replace(&mut room.name, want);
        return Ok(old != room.name);
    }
    if path.matches(&[("rooms", true), ("profile", false)]) {
        let idx = path.segments[0].1.unwrap_or(0);
        let want = as_str(&field, value)?.trim().to_string();
        let total = cfg.rooms.len();
        let room = cfg
            .rooms
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个房间）"),
            })?;
        let old = room.profile.clone().unwrap_or_default();
        room.profile = if want.is_empty() { None } else { Some(want) };
        return Ok(old != room.profile.clone().unwrap_or_default());
    }

    // ── 平台 ─────────────────────────────────────────────
    //
    // 平台段的所有写入都先确保条目存在（`entry_or_default`）：`config.yml`
    // 出厂是 `platforms_cfg: {}`，用户第一次在界面上开某个平台时，这里若
    // 直接 `get_mut` 会报「未知平台」，等于所有平台都不可配置——而平台在
    // 能力矩阵里是存在的，只是配置里还没实例化。矩阵没登记的平台仍拒绝，
    // 否则前端能凭一次 PUT 往配置里塞任意 key。
    if let Some(key) = path.matches_platform("enabled") {
        let want = as_bool(&field, value)?;
        let p = platform_mut(cfg, &key, &field)?;
        let old = p.enabled;
        p.enabled = want;
        return Ok(old != want);
    }
    if let Some(key) = path.matches_platform("use_proxy") {
        let want = as_bool(&field, value)?;
        let p = platform_mut(cfg, &key, &field)?;
        let old = p.use_proxy;
        p.use_proxy = want;
        return Ok(old != want);
    }
    if let Some(key) = path.matches_platform("preferred_codec") {
        let want = as_str(&field, value)?.to_string();
        let p = platform_mut(cfg, &key, &field)?;
        let old = std::mem::replace(&mut p.preferred_codec, want);
        return Ok(old != p.preferred_codec);
    }
    // 聚合平台子平台代理覆盖：`platforms_cfg.<id>.sub_proxies`。
    //
    // 它不是能力矩阵里的普通字段（值是 `{子平台号: true/false}` 而不是字符串，
    // 前端由「子平台代理」二级弹窗整体提交），所以必须单独做类型化解析；
    // 否则会掉进下面的 `extra` 分支，被当成未声明 key 拒绝，表现为「弹窗怎么都
    // 保存不了」。
    if let Some(key) = path.matches_platform("sub_proxies") {
        let map: std::collections::BTreeMap<String, bool> = serde_json::from_value(value.clone())
            .map_err(|e| UpdateError::BadValue {
            field: field.clone(),
            msg: format!("子平台代理需要 `{{\"子平台号\": true/false}}` 形式：{e}"),
        })?;
        // 键是鲍鱼子平台编号（纯数字）。收紧形态，避免这个口子被用来往配置里
        // 塞任意 key。
        if let Some(bad) = map
            .keys()
            .find(|k| k.is_empty() || !k.chars().all(|c| c.is_ascii_digit()))
        {
            return Err(UpdateError::BadValue {
                field: field.clone(),
                msg: format!("非法子平台编号 `{bad}`"),
            });
        }
        let p = platform_mut(cfg, &key, &field)?;
        let old = std::mem::replace(&mut p.sub_proxies, map);
        return Ok(old != p.sub_proxies);
    }

    // 平台字符串字段（含凭据）：`username`/`password`/`cookie`/`language`。
    //
    // 这几项在能力矩阵里是**普通文本字段**（`PlatformField::text`），前端按
    // 同一套控件渲染，所以后端也必须允许写入——否则「填了账号密码点保存」
    // 会得到 403，用户只能去手改 `config.yml`，而红线 4 要求配置只有一个
    // 入口。凭据能写进来不等于能读回去：`GET /api/config` 永远走 `masked()`。
    //
    // 掩码回写必须拦：前端拿到的是 `***`（旧版服务端可能为 `ab***yz`），原样提交回来会把真实凭据覆盖成
    // 星号（与整份替换同一个事故，只是范围小一点）。
    for slot in ["username", "password", "cookie", "language"] {
        if let Some(key) = path.matches_platform(slot) {
            let want = as_str(&field, value)?.to_string();
            // 掩码回写在这里是**静默无操作**，与路由层的 `skipped: masked`
            // 同义：前端拿到的就是整段 `***`，提交回来不该被当成新值。
            // 判据用 `is_masked` 而不是 `== MASK_TOKEN`，因为密码框预填的
            // 是带首尾的形态。
            if vigilrec_config::mask::is_masked(&want) {
                return Ok(false);
            }
            // 平台 Cookie 的部分掩码（含 `⋯`）回写同样是**静默无操作**：
            // 前端展示的就是中间打码后的串，原样提交回来不能把真值覆盖成掩码。
            if slot == "cookie" && vigilrec_config::mask::is_partial_mask(&want) {
                return Ok(false);
            }
            let p = platform_mut(cfg, &key, &field)?;
            let target = match slot {
                "username" => &mut p.username,
                "password" => &mut p.password,
                "cookie" => &mut p.cookie,
                _ => &mut p.language,
            };
            let old = std::mem::replace(target, want);
            return Ok(old != *target);
        }
    }

    // 能力矩阵声明的其余平台字段（`douyin.quality`、`agora.app_id`…）落 `extra`。
    //
    // 落点是 `extra` 而不是给 `PlatformConfig` 加字段：矩阵是开放集合，每加
    // 一个平台就往结构体里塞一个字段会让配置结构随平台数量膨胀，且旧
    // `config.yml` 无法表达。`extra` 本来就是「平台私有参数」的容器，
    // 适配器按 key 取值（如 stripchat 的 `preferred_resolution`）。
    //
    // 只允许写矩阵**声明过**的 key：`extra` 会被适配器当作可信参数读，
    // 放开任意 key 等于让前端能改 `mouflon_keys` 这类内部开关。
    if let Some((id, key)) = path.split_platform_field() {
        let declared = vigilrec_sources::capability::find(&id)
            .is_some_and(|cap| cap.fields.iter().any(|f| f.key == key));
        if declared {
            let want = as_str(&field, value)?.to_string();
            if vigilrec_config::mask::is_masked(&want) {
                return Ok(false);
            }
            let p = platform_mut(cfg, &id, &field)?;
            let old = p.extra.insert(key, want.clone());
            return Ok(old.as_deref() != Some(want.as_str()));
        }
    }

    // ── 告警配置整段替换（`POST /api/alert/config`） ─────────
    //
    // 渠道 `url`/`extra` 与 `alert.webhook` 都是凭据：`GET /api/config` 回来的是
    // `***`。整体替换按「同下标沿用旧值」处理掩码，避免用户只改 `min_interval`
    // 就把已配好的 token 覆盖成星号；新增渠道（下标越界）不允许填掩码。
    if path.matches(&[("alert", false)]) {
        let raw: vigilrec_config::AlertConfig =
            serde_json::from_value(value.clone()).map_err(|e| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("告警配置格式错误：{e}"),
            })?;
        if raw.min_interval < 0 {
            return Err(UpdateError::BadValue {
                field: field.clone(),
                msg: "去重窗口不得为负".into(),
            });
        }
        let old = cfg.alert.clone();
        let mut next = vigilrec_config::AlertConfig {
            webhook: if vigilrec_config::mask::is_masked(&raw.webhook) {
                old.webhook.clone()
            } else {
                raw.webhook
            },
            min_interval: raw.min_interval,
            notify_on: raw.notify_on,
            channels: Vec::with_capacity(raw.channels.len()),
        };
        for (i, ch) in raw.channels.into_iter().enumerate() {
            if ch.kind.trim().is_empty() || vigilrec_notify::ChannelKind::parse(&ch.kind).is_none()
            {
                return Err(UpdateError::BadValue {
                    field: field.clone(),
                    msg: format!("未知渠道类型 `{}`", ch.kind),
                });
            }
            let prev = old.channels.get(i);
            next.channels.push(vigilrec_config::AlertChannel {
                kind: ch.kind,
                url: if vigilrec_config::mask::is_masked(&ch.url) {
                    prev.map(|p| p.url.clone()).unwrap_or_default()
                } else {
                    ch.url
                },
                extra: if vigilrec_config::mask::is_masked(&ch.extra) {
                    prev.map(|p| p.extra.clone()).unwrap_or_default()
                } else {
                    ch.extra
                },
            });
        }
        let changed = next != old;
        cfg.alert = next;
        return Ok(changed);
    }

    // ── 全局设置（全部显式列举，未列出的即不可写） ─────────
    macro_rules! simple {
        ($path:literal, $needle:expr, $get:expr, $set:expr, $conv:ident) => {
            if path.matches(&$needle) {
                let want = $conv(&field, value)?;
                let old = $get(cfg);
                if old == want {
                    return Ok(false);
                }
                $set(cfg, want);
                return Ok(true);
            }
        };
    }

    simple!(
        "recorder.interval",
        [("recorder", false), ("interval", false)],
        |c: &Config| c.recorder.interval,
        |c: &mut Config, v| c.recorder.interval = v,
        as_i64
    );
    simple!(
        "recorder.max_concurrent",
        [("recorder", false), ("max_concurrent", false)],
        |c: &Config| c.recorder.max_concurrent,
        |c: &mut Config, v| c.recorder.max_concurrent = v,
        as_i64
    );
    simple!(
        "recorder.max_duration",
        [("recorder", false), ("max_duration", false)],
        |c: &Config| c.recorder.max_duration,
        |c: &mut Config, v| c.recorder.max_duration = v,
        as_i64
    );
    simple!(
        "recorder.max_size_mb",
        [("recorder", false), ("max_size_mb", false)],
        |c: &Config| c.recorder.max_size_mb,
        |c: &mut Config, v| c.recorder.max_size_mb = v,
        as_i64
    );
    simple!(
        "recorder.audio_only",
        [("recorder", false), ("audio_only", false)],
        |c: &Config| c.recorder.audio_only,
        |c: &mut Config, v| c.recorder.audio_only = v,
        as_bool
    );
    simple!(
        "record.poll_interval_ms",
        [("record", false), ("poll_interval_ms", false)],
        |c: &Config| c.record.poll_interval_ms,
        |c: &mut Config, v| c.record.poll_interval_ms = v,
        as_i64
    );
    simple!(
        "record.write_queue",
        [("record", false), ("write_queue", false)],
        |c: &Config| c.record.write_queue,
        |c: &mut Config, v| c.record.write_queue = v,
        as_i64
    );
    simple!(
        "record.empty_round_limit",
        [("record", false), ("empty_round_limit", false)],
        |c: &Config| c.record.empty_round_limit,
        |c: &mut Config, v| c.record.empty_round_limit = v,
        as_i64
    );
    simple!(
        "record.pending_limit",
        [("record", false), ("pending_limit", false)],
        |c: &Config| c.record.pending_limit,
        |c: &mut Config, v| c.record.pending_limit = v,
        as_i64
    );
    simple!(
        "record.segment_fail_limit",
        [("record", false), ("segment_fail_limit", false)],
        |c: &Config| c.record.segment_fail_limit,
        |c: &mut Config, v| c.record.segment_fail_limit = v,
        as_i64
    );
    simple!(
        "output.staging",
        [("output", false), ("staging", false)],
        |c: &Config| c.output.staging.clone(),
        |c: &mut Config, v| c.output.staging = v,
        as_str_owned
    );
    simple!(
        "output.archive",
        [("output", false), ("archive", false)],
        |c: &Config| c.output.archive.clone(),
        |c: &mut Config, v| c.output.archive = v,
        as_str_owned
    );
    simple!(
        "output.keep_source",
        [("output", false), ("keep_source", false)],
        |c: &Config| c.output.keep_source,
        |c: &mut Config, v| c.output.keep_source = v,
        as_bool
    );
    simple!(
        "output.min_archive_mb",
        [("output", false), ("min_archive_mb", false)],
        |c: &Config| c.output.min_archive_mb,
        |c: &mut Config, v| c.output.min_archive_mb = v,
        as_i64
    );
    simple!(
        "output.archive_merge_enabled",
        [("output", false), ("archive_merge_enabled", false)],
        |c: &Config| c.output.archive_merge_enabled,
        |c: &mut Config, v| c.output.archive_merge_enabled = v,
        as_bool
    );
    simple!(
        "output.archive_merge_mode",
        [("output", false), ("archive_merge_mode", false)],
        |c: &Config| c.output.archive_merge_mode.clone(),
        |c: &mut Config, v| c.output.archive_merge_mode = v,
        as_str_owned
    );
    simple!(
        "output.archive_merge_parts_per_group",
        [("output", false), ("archive_merge_parts_per_group", false)],
        |c: &Config| c.output.archive_merge_parts_per_group,
        |c: &mut Config, v| c.output.archive_merge_parts_per_group = v,
        as_i64
    );
    simple!(
        "output.archive_merge_max_duration_sec",
        [("output", false), ("archive_merge_max_duration_sec", false)],
        |c: &Config| c.output.archive_merge_max_duration_sec,
        |c: &mut Config, v| c.output.archive_merge_max_duration_sec = v,
        as_i64
    );
    simple!(
        "output.archive_merge_max_size_mb",
        [("output", false), ("archive_merge_max_size_mb", false)],
        |c: &Config| c.output.archive_merge_max_size_mb,
        |c: &mut Config, v| c.output.archive_merge_max_size_mb = v,
        as_i64
    );
    simple!(
        "output.archive_merge_delete_parts",
        [("output", false), ("archive_merge_delete_parts", false)],
        |c: &Config| c.output.archive_merge_delete_parts,
        |c: &mut Config, v| c.output.archive_merge_delete_parts = v,
        as_bool
    );
    simple!(
        "output.archive_merge_copy",
        [("output", false), ("archive_merge_copy", false)],
        |c: &Config| c.output.archive_merge_copy,
        |c: &mut Config, v| c.output.archive_merge_copy = v,
        as_bool
    );
    simple!(
        "recorder.min_valid_duration",
        [("recorder", false), ("min_valid_duration", false)],
        |c: &Config| c.recorder.min_valid_duration,
        |c: &mut Config, v| c.recorder.min_valid_duration = v,
        as_f64
    );
    simple!(
        "recorder.stall_timeout",
        [("recorder", false), ("stall_timeout", false)],
        |c: &Config| c.recorder.stall_timeout,
        |c: &mut Config, v| c.recorder.stall_timeout = v,
        as_i64
    );
    // 串行启动闸门 / 最小有效体积 / CDN 故障加速倍数：`0` 分别表示
    // 不放行等待、由 normalize 回落 1MB、关闭加速，所以下限是 0。
    simple!(
        "recorder.start_gate_seconds",
        [("recorder", false), ("start_gate_seconds", false)],
        |c: &Config| c.recorder.start_gate_seconds,
        |c: &mut Config, v| c.recorder.start_gate_seconds = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.min_file_size_mb",
        [("recorder", false), ("min_file_size_mb", false)],
        |c: &Config| c.recorder.min_file_size_mb,
        |c: &mut Config, v| c.recorder.min_file_size_mb = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.stall_err_divisor",
        [("recorder", false), ("stall_err_divisor", false)],
        |c: &Config| c.recorder.stall_err_divisor,
        |c: &mut Config, v| c.recorder.stall_err_divisor = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.max_retries",
        [("recorder", false), ("max_retries", false)],
        |c: &Config| c.recorder.max_retries,
        |c: &mut Config, v| c.recorder.max_retries = v,
        as_i64
    );
    simple!(
        "recorder.segment_concurrency",
        [("recorder", false), ("segment_concurrency", false)],
        |c: &Config| c.recorder.segment_concurrency,
        |c: &mut Config, v| c.recorder.segment_concurrency = v,
        as_i64
    );
    // 命名模板：archive 用 `file_template`，staging 用 `staging_template`。
    // 空串由 normalize 回落默认，故允许写空。
    simple!(
        "recorder.file_template",
        [("recorder", false), ("file_template", false)],
        |c: &Config| c.recorder.file_template.clone(),
        |c: &mut Config, v| c.recorder.file_template = v,
        as_str_owned
    );
    simple!(
        "recorder.staging_template",
        [("recorder", false), ("staging_template", false)],
        |c: &Config| c.recorder.staging_template.clone(),
        |c: &mut Config, v| c.recorder.staging_template = v,
        as_str_owned
    );
    // FLV 直链的读超时 / 退避上限 / 读缓冲（11-媒体面 §6.3）。
    // `0` 不是「禁用」而是「沿用内置默认」，所以下限只能是 0。
    simple!(
        "recorder.flv.rw_timeout_sec",
        [
            ("recorder", false),
            ("flv", false),
            ("rw_timeout_sec", false)
        ],
        |c: &Config| c.recorder.flv.rw_timeout_sec,
        |c: &mut Config, v| c.recorder.flv.rw_timeout_sec = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.flv.buf_size_kb",
        [("recorder", false), ("flv", false), ("buf_size_kb", false)],
        |c: &Config| c.recorder.flv.buf_size_kb,
        |c: &mut Config, v| c.recorder.flv.buf_size_kb = v,
        as_nonneg_i64
    );
    simple!(
        "recorder.flv.reconnect_delay_max",
        [
            ("recorder", false),
            ("flv", false),
            ("reconnect_delay_max", false)
        ],
        |c: &Config| c.recorder.flv.reconnect_delay_max,
        |c: &mut Config, v| c.recorder.flv.reconnect_delay_max = v,
        as_nonneg_i64
    );
    // 04§12.5「指标导出」：metrics_path 改错会撞内建路由（app.rs 已有 RESERVED_PATHS
    // 兜底回退），所以这里只要求非空且以 / 开头，具体冲突留给路由层裁决。
    simple!(
        "observe.prometheus",
        [("observe", false), ("prometheus", false)],
        |c: &Config| c.observe.prometheus,
        |c: &mut Config, v| c.observe.prometheus = v,
        as_bool
    );
    simple!(
        "observe.metrics_path",
        [("observe", false), ("metrics_path", false)],
        |c: &Config| c.observe.metrics_path.clone(),
        |c: &mut Config, v| c.observe.metrics_path = v,
        as_str_owned
    );
    if path.matches(&[("observe", false), ("room_label_len", false)]) {
        let v = as_i64(&field, value)?;
        if v < 0 {
            return Err(UpdateError::BadValue {
                field: field.clone(),
                msg: "不得为负".into(),
            });
        }
        let want = v as usize;
        if cfg.observe.room_label_len == want {
            return Ok(false);
        }
        cfg.observe.room_label_len = want;
        return Ok(true);
    }
    simple!(
        "monitor.disk_min_free_gb",
        [("monitor", false), ("disk_min_free_gb", false)],
        |c: &Config| c.monitor.disk_min_free_gb,
        |c: &mut Config, v| c.monitor.disk_min_free_gb = v,
        as_i64
    );
    simple!(
        "post.gen_srt",
        [("post", false), ("gen_srt", false)],
        |c: &Config| c.post.gen_srt,
        |c: &mut Config, v| c.post.gen_srt = v,
        as_bool
    );
    simple!(
        "post.workers",
        [("post", false), ("workers", false)],
        |c: &Config| c.post.workers,
        |c: &mut Config, v| c.post.workers = v,
        as_i64
    );
    simple!(
        "post.adaptive_concurrency",
        [("post", false), ("adaptive_concurrency", false)],
        |c: &Config| c.post.adaptive_concurrency,
        |c: &mut Config, v| c.post.adaptive_concurrency = v,
        as_bool
    );
    simple!(
        "post.cpu_high_pct",
        [("post", false), ("cpu_high_pct", false)],
        |c: &Config| c.post.cpu_high_pct,
        |c: &mut Config, v| c.post.cpu_high_pct = v,
        as_f64
    );
    simple!(
        "post.cpu_low_pct",
        [("post", false), ("cpu_low_pct", false)],
        |c: &Config| c.post.cpu_low_pct,
        |c: &mut Config, v| c.post.cpu_low_pct = v,
        as_f64
    );
    simple!(
        "post.queue_size",
        [("post", false), ("queue_size", false)],
        |c: &Config| c.post.queue_size,
        |c: &mut Config, v| c.post.queue_size = v,
        as_i64
    );
    // 「管道」页逐项开关：`pipeline.stages[i].enabled`。
    //
    // 阶段是数组不是固定字段，所以单独一个分支；只开 `enabled` 一项，
    // `options` 仍是 `config.yml` 里手写的结构化值（不同节点参数集不同，
    // 前端没有通用编辑器）。
    if path.matches(&[("pipeline", false), ("stages", true), ("enabled", false)]) {
        let idx = path.segments[1].1.unwrap_or(0);
        let want = as_bool(&field, value)?;
        let total = cfg.pipeline.stages.len();
        let stage = cfg
            .pipeline
            .stages
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个阶段）"),
            })?;
        let old = stage.enabled.unwrap_or(false);
        stage.enabled = Some(want);
        return Ok(old != want);
    }
    // 管道阶段参数：`pipeline.stages[i].options.<key>`。
    //
    // 只放行内建节点真正消费的四个键（见 `vigilrec_post::service::BUILTIN_NODE_PARAMS`），
    // 其它键一律拒绝——否则写进 `options` 也没人读，等于制造假配置。
    if let Some((idx, key)) = path.matches_stage_option() {
        let yaml = match key {
            "at_sec" => {
                let n = as_f64(&field, value)?;
                if !n.is_finite() || n < 0.0 {
                    return Err(UpdateError::BadValue {
                        field: field.clone(),
                        msg: "取帧秒数必须是非负有限数".into(),
                    });
                }
                serde_yaml::Value::from(n)
            }
            "codec" | "bitrate" => {
                let s = as_str_owned(&field, value)?;
                let s = s.trim().to_string();
                if s.is_empty() {
                    return Err(UpdateError::BadValue {
                        field: field.clone(),
                        msg: "不能为空".into(),
                    });
                }
                serde_yaml::Value::String(s)
            }
            "keep_original" => serde_yaml::Value::Bool(as_bool(&field, value)?),
            other => {
                return Err(UpdateError::BadPath(format!(
                    "不支持的节点参数 `{other}`；仅支持 at_sec/codec/bitrate/keep_original"
                )))
            }
        };
        let total = cfg.pipeline.stages.len();
        let stage = cfg
            .pipeline
            .stages
            .get_mut(idx)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("下标 {idx} 越界（共 {total} 个阶段）"),
            })?;
        let options = stage
            .options
            .get_or_insert_with(std::collections::BTreeMap::new);
        let old = options.insert(key.to_string(), yaml.clone());
        return Ok(old.as_ref() != Some(&yaml));
    }
    simple!(
        "proxy.url",
        [("proxy", false), ("url", false)],
        |c: &Config| c.proxy.url.clone(),
        |c: &mut Config, v| c.proxy.url = v,
        as_str_owned
    );
    // Agora 的音频策略。`crates/app/src/engine.rs` 的 `agora_audio_mode` 是唯一
    // 读取点，取值为 `aac`（转 AAC 128k）或 `copy`（零转码直接拷 Opus）。
    // 只有这一个字段值得开放：`identity_file`/`sign_timeout`/`frame_rate_mode`/
    // `max_size_mb` 在 Rust 侧没有读取点（切分走 `recorder.*`，帧率由 RTP
    // 时间戳决定），给它们开写入口等于制造「改了没反应」的假配置。
    simple!(
        "agora.audio_mode",
        [("agora", false), ("audio_mode", false)],
        |c: &Config| c.agora.audio_mode.clone(),
        |c: &mut Config, v| c.agora.audio_mode = v,
        as_str_owned
    );
    simple!(
        "mouflon.worker_url",
        [("mouflon", false), ("worker_url", false)],
        |c: &Config| c.mouflon.worker_url.clone(),
        |c: &mut Config, v| c.mouflon.worker_url = v,
        as_str_owned
    );
    simple!(
        "mouflon.sync_interval",
        [("mouflon", false), ("sync_interval", false)],
        |c: &Config| c.mouflon.sync_interval,
        |c: &mut Config, v| c.mouflon.sync_interval = v,
        as_i64
    );
    // Worker 鉴权 token 可写：旧前端（`refs/girlcams` 对应页面的 MOUFLON 区）
    // 就是在这个位置填的，不给写就只能手改 `config.yml`，违反红线 4「配置只有
    // 一个入口」。掩码回写必须拦——`Config::masked()` 会把它遮成 `***`，
    // 原样提交回来会把真实 token 覆盖成星号，之后 Worker 全部 401。
    if path.matches(&[("mouflon", false), ("auth_token", false)]) {
        let want = as_str(&field, value)?.to_string();
        if vigilrec_config::mask::is_masked(&want) {
            return Ok(false);
        }
        let old = std::mem::replace(&mut cfg.mouflon.auth_token, want);
        return Ok(old != cfg.mouflon.auth_token);
    }
    simple!(
        "net.proxies.api",
        [("net", false), ("proxies", false), ("api", false)],
        |c: &Config| c.net.proxies.api.clone(),
        |c: &mut Config, v| c.net.proxies.api = v,
        as_str_owned
    );
    simple!(
        "net.proxies.cdn",
        [("net", false), ("proxies", false), ("cdn", false)],
        |c: &Config| c.net.proxies.cdn.clone(),
        |c: &mut Config, v| c.net.proxies.cdn = v,
        as_str_owned
    );
    simple!(
        "net.proxies.browse",
        [("net", false), ("proxies", false), ("browse", false)],
        |c: &Config| c.net.proxies.browse.clone(),
        |c: &mut Config, v| c.net.proxies.browse = v,
        as_str_owned
    );
    // 上传腿（封面抓取 / 成品上传，见 model.rs `ProxiesConfig::upload`）：与
    // api/cdn/browse 平级，前端 `setSharedProxy` 一次写四腿，漏了这里会让
    // 「保存共用出口」在第四次写入时抛 `config.not_writable`(403)。
    simple!(
        "net.proxies.upload",
        [("net", false), ("proxies", false), ("upload", false)],
        |c: &Config| c.net.proxies.upload.clone(),
        |c: &mut Config, v| c.net.proxies.upload = v,
        as_str_owned
    );
    // 期望出口地区（ISO 3166-1 alpha-2）：`cdn-cgi/trace` 的 `loc=` 与它不符
    // 就记 `proxy_exit_mismatch`（22§4.2）。空 = 不校验。
    simple!(
        "net.proxies.expected_exit_loc",
        [
            ("net", false),
            ("proxies", false),
            ("expected_exit_loc", false)
        ],
        |c: &Config| c.net.proxies.expected_exit_loc.clone(),
        |c: &mut Config, v| c.net.proxies.expected_exit_loc = v,
        as_str_owned
    );
    // 分腿限流。`per_platform_rps` 的 0 表示「不设平台级闸」，不是「禁止」，
    // 所以下限只能是 0，不能用 `min = 1` 那套。
    simple!(
        "net.limits.per_host_rps",
        [("net", false), ("limits", false), ("per_host_rps", false)],
        |c: &Config| c.net.limits.per_host_rps,
        |c: &mut Config, v| c.net.limits.per_host_rps = v,
        as_i64
    );
    simple!(
        "net.limits.per_platform_rps",
        [
            ("net", false),
            ("limits", false),
            ("per_platform_rps", false)
        ],
        |c: &Config| c.net.limits.per_platform_rps,
        |c: &mut Config, v| c.net.limits.per_platform_rps = v,
        as_i64
    );
    simple!(
        "net.limits.global_concurrency",
        [
            ("net", false),
            ("limits", false),
            ("global_concurrency", false)
        ],
        |c: &Config| c.net.limits.global_concurrency,
        |c: &mut Config, v| c.net.limits.global_concurrency = v,
        as_i64
    );

    // ── 少数需要额外校验的字段 ─────────────────────────────
    if path.matches(&[("proxy", false), ("platforms", false)]) {
        let want = as_str_vec(&field, value)?;
        let old = cfg.proxy.platforms.clone();
        cfg.proxy.platforms = want;
        return Ok(old != cfg.proxy.platforms);
    }
    if path.matches(&[("net", false), ("ech_hosts", false)]) {
        let want = as_str_vec(&field, value)?;
        let old = cfg.net.ech_hosts.clone();
        cfg.net.ech_hosts = want;
        return Ok(old != cfg.net.ech_hosts);
    }
    // 备份代理列表。空串元素在 `ProxyLegs::apply` 里会被跳过，但这里先剔掉：
    // 前端「加一行」按钮留的空行不该占一个备份位，否则 `proxy/status` 的
    // `backups` 计数会骗人（显示 2 条实际只有 1 条可用）。
    if path.matches(&[("net", false), ("proxy_backups", false)]) {
        let want: Vec<String> = as_str_vec(&field, value)?
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let old = cfg.net.proxy_backups.clone();
        cfg.net.proxy_backups = want;
        return Ok(old != cfg.net.proxy_backups);
    }
    // 兜底策略：`direct`（代理全灭直连）/ `fail`（报错）。枚举，所以不用 simple!。
    //
    // 为什么不是 `simple!`：写进别的值会被 `validate` 拒，但那条错误不带
    // `field`，前端只能弹「配置非法」看不出是哪一项。在这里拦能给准 detail。
    if path.matches(&[("net", false), ("proxy_fallback", false)]) {
        let want = as_str(&field, value)?.trim().to_string();
        if !matches!(want.as_str(), "direct" | "fail") {
            return Err(UpdateError::BadValue {
                field,
                msg: "只允许 direct / fail".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.net.proxy_fallback, want);
        return Ok(old != cfg.net.proxy_fallback);
    }
    // 分腿独立认证 `net.proxy_auth.<leg>.<username|password>`。
    //
    // 与 URL 内嵌 `socks5://user:pass@host:port` 并存，两者都给时以独立字段
    // 为准（`crates/config/src/model.rs` 的 `ProxyCredential` 注释）。密码含
    // `@` / `:` / `/` 时必须走这里——URL 里这些字符要百分号编码，手填极易错。
    //
    // 掩码回写必须忽略：`/api/config` 把已存的密码吐成 `***`，用户没改就保存
    // 会把它写回来，那等于把真实密码替换成三个星号。
    if let Some((leg, slot)) = path.matches_proxy_auth() {
        let want = as_str(&field, value)?.to_string();
        if vigilrec_config::mask::is_masked(&want) {
            return Ok(false);
        }
        let cred = match leg.as_str() {
            "api" => &mut cfg.net.proxy_auth.api,
            "cdn" => &mut cfg.net.proxy_auth.cdn,
            "browse" => &mut cfg.net.proxy_auth.browse,
            "upload" => &mut cfg.net.proxy_auth.upload,
            _ => unreachable!("matches_proxy_auth 只认四腿"),
        };
        let target = if slot == "username" {
            &mut cred.username
        } else {
            &mut cred.password
        };
        let old = std::mem::replace(target, want);
        return Ok(old != *target);
    }
    if path.matches(&[("net", false), ("browser_profile", false)]) {
        let want = as_str(&field, value)?.to_string();
        if !matches!(want.as_str(), "chrome" | "safari" | "firefox") {
            return Err(UpdateError::BadValue {
                field,
                msg: "只允许 chrome / safari / firefox".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.net.browser_profile, want);
        return Ok(old != cfg.net.browser_profile);
    }
    if path.matches(&[("rpc", false), ("bind", false)]) {
        let want = as_str(&field, value)?.trim().to_string();
        if want.is_empty() {
            return Err(UpdateError::BadValue {
                field,
                msg: "监听地址不得为空".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.rpc.bind, want);
        return Ok(old != cfg.rpc.bind);
    }

    // ── 域 Profile（07§4.1） ────────────────────────────────
    //
    // 白名单逐字段列出而不是整段替换：profiles 里混着代理 URL 与 NSFW 策略，
    // 整段 PUT 会让一次「改轮询间隔」把别人的凭据覆盖掉。
    if path.segments.len() >= 3 && path.segments[0].0 == "profiles" && path.segments[1].1.is_none()
    {
        let id = path.segments[1].0.as_str();
        let cfg_profile = cfg
            .profiles
            .get_mut(id)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.clone(),
                msg: format!("域 Profile `{id}` 不存在"),
            })?;

        // profiles.<id>.<标量>：域类型 / 基础轮询 / DAG 模板 / 存储根
        if path.segments.len() == 3 && path.segments[2].1.is_none() {
            match path.segments[2].0.as_str() {
                "kind" => {
                    let want = as_str(&field, value)?;
                    let kind = match want {
                        "fsw" => vigilrec_config::DomainKind::Fsw,
                        "nsfw" => vigilrec_config::DomainKind::Nsfw,
                        _ => {
                            return Err(UpdateError::BadValue {
                                field,
                                msg: "域类型只允许 fsw / nsfw".into(),
                            })
                        }
                    };
                    let old = std::mem::replace(&mut cfg_profile.kind, kind);
                    return Ok(old != kind);
                }
                "poll_base_sec" => {
                    let want = as_i64(&field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field,
                            msg: "轮询间隔不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(&mut cfg_profile.poll_base_sec, want);
                    return Ok(old != want);
                }
                "pipeline_ref" => {
                    let want = as_str(&field, value)?.to_string();
                    let old = std::mem::replace(&mut cfg_profile.pipeline_ref, want);
                    return Ok(old != cfg_profile.pipeline_ref);
                }
                "storage_root" => {
                    let want = as_str(&field, value)?.trim().to_string();
                    let old = std::mem::replace(&mut cfg_profile.storage_root, want);
                    return Ok(old != cfg_profile.storage_root);
                }
                _ => {}
            }
        }

        // profiles.<id>.<子结构>.<字段>
        if path.segments.len() == 4 && path.segments[2].1.is_none() && path.segments[3].1.is_none()
        {
            let group = path.segments[2].0.as_str();
            let key = path.segments[3].0.as_str();
            match group {
                "probe_budget" => {
                    let want = as_i64(&field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field,
                            msg: "探测预算不得为负".into(),
                        });
                    }
                    let slot = match key {
                        "max_inflight" => &mut cfg_profile.probe_budget.max_inflight,
                        "min_interval_ms" => &mut cfg_profile.probe_budget.min_interval_ms,
                        _ => return Err(UpdateError::NotWritable(field)),
                    };
                    let old = std::mem::replace(slot, want);
                    return Ok(old != want);
                }
                "disk_watermark" => {
                    let want = as_i64(&field, value)?;
                    let slot = match key {
                        "warn_pct" => &mut cfg_profile.disk_watermark.warn_pct,
                        "stop_pct" => &mut cfg_profile.disk_watermark.stop_pct,
                        "reserve_bytes" => &mut cfg_profile.disk_watermark.reserve_bytes,
                        _ => return Err(UpdateError::NotWritable(field)),
                    };
                    if want < 0 || (key != "reserve_bytes" && want > 100) {
                        return Err(UpdateError::BadValue {
                            field,
                            msg: "水位百分比必须在 0..100，预留字节不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(slot, want);
                    return Ok(old != want);
                }
                "retention" => {
                    let slot = match key {
                        "delete_suspect_first" => {
                            let want = as_bool(&field, value)?;
                            let old = std::mem::replace(
                                &mut cfg_profile.retention.delete_suspect_first,
                                want,
                            );
                            return Ok(old != want);
                        }
                        "max_retain_days" => &mut cfg_profile.retention.max_retain_days,
                        "max_total_gb" => &mut cfg_profile.retention.max_total_gb,
                        "max_items" => &mut cfg_profile.retention.max_items,
                        _ => return Err(UpdateError::NotWritable(field)),
                    };
                    let want = as_i64(&field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field,
                            msg: "留存阈值不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(slot, want);
                    return Ok(old != want);
                }
                "nsfw_guard" => match key {
                    "blur_radius" => {
                        let want = as_i64(&field, value)?;
                        if !(0..=200).contains(&want) {
                            return Err(UpdateError::BadValue {
                                field,
                                msg: "打码半径必须在 0..200".into(),
                            });
                        }
                        let old = std::mem::replace(&mut cfg_profile.nsfw_guard.blur_radius, want);
                        return Ok(old != want);
                    }
                    "blur_thumbnails" | "skip_sensitive_frames" | "require_confirm" => {
                        let want = Some(as_bool(&field, value)?);
                        let slot = match key {
                            "blur_thumbnails" => &mut cfg_profile.nsfw_guard.blur_thumbnails,
                            "skip_sensitive_frames" => {
                                &mut cfg_profile.nsfw_guard.skip_sensitive_frames
                            }
                            _ => &mut cfg_profile.nsfw_guard.require_confirm,
                        };
                        let old = std::mem::replace(slot, want);
                        return Ok(old != want);
                    }
                    _ => return Err(UpdateError::NotWritable(field)),
                },
                _ => return Err(UpdateError::NotWritable(field)),
            }
        }

        // profiles.<id>.platform_proxies.<平台>.<腿>：P0-2 域级代理的写入口
        if path.segments.len() == 5
            && path.segments[2].0 == "platform_proxies"
            && path.segments[3].1.is_none()
            && path.segments[4].1.is_none()
        {
            let want = as_str(&field, value)?.trim().to_string();
            if !want.is_empty() {
                let host = vigilrec_config::security::strip_userinfo(&want);
                if !host.contains("://") || host.split_once("://").is_none_or(|(_, h)| h.is_empty())
                {
                    return Err(UpdateError::BadValue {
                        field,
                        msg: "代理地址必须是 `scheme://host[:port]`，留空表示直连".into(),
                    });
                }
            }
            let group = cfg_profile
                .platform_proxies
                .entry(path.segments[3].0.clone())
                .or_default();
            let slot = match path.segments[4].0.as_str() {
                "api" => &mut group.api,
                "cdn" => &mut group.cdn,
                "browse" => &mut group.browse,
                _ => return Err(UpdateError::NotWritable(field)),
            };
            let old = std::mem::replace(slot, want);
            return Ok(old != *slot);
        }

        // profiles.<id>.platform_overrides.<平台>.poll_base_sec：平台独立配置
        //
        // 与 platform_proxies 分开两段而不是合并成「按平台名分派」：两者的值是
        // 不同类型（String vs i64），合并后每个分支都要先判类型再解引用，
        // 出错时错误信息会变成「这个平台的这个字段不可写」，看不出是哪一类。
        if path.segments.len() == 5
            && path.segments[2].0 == "platform_overrides"
            && path.segments[3].1.is_none()
            && path.segments[4].1.is_none()
        {
            let key = path.segments[4].0.as_str();
            let plat = path.segments[3].0.clone();
            match key {
                "poll_base_sec" | "probe_max_inflight" | "probe_min_interval_ms" => {
                    let want = as_i64(&field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field,
                            msg: "不得为负（0=跟随通用配置）".into(),
                        });
                    }
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = match key {
                        "poll_base_sec" => std::mem::replace(&mut ov.poll_base_sec, want),
                        "probe_max_inflight" => std::mem::replace(&mut ov.probe_max_inflight, want),
                        _ => std::mem::replace(&mut ov.probe_min_interval_ms, want),
                    };
                    return Ok(old != want);
                }
                "storage_root" => {
                    let want = as_str(&field, value)?.trim().to_string();
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = std::mem::replace(&mut ov.storage_root, want);
                    return Ok(old != ov.storage_root);
                }
                // 站点类型是枚举：空串 = 清掉覆盖（跟随通用），`fsw`/`nsfw` = 平台独立。
                // 不用 serde 反序列化是因为这里只接受两个小写字面量，手写 match
                // 能把错误消息写成中文的「只接受 fsw / nsfw」，而不是 serde 的英文报错。
                "kind" => {
                    let raw = as_str(&field, value)?.trim().to_ascii_lowercase();
                    let want = match raw.as_str() {
                        "" => None,
                        "fsw" => Some(vigilrec_config::DomainKind::Fsw),
                        "nsfw" => Some(vigilrec_config::DomainKind::Nsfw),
                        _ => {
                            return Err(UpdateError::BadValue {
                                field,
                                msg: "只接受 fsw / nsfw（留空=跟随通用配置）".into(),
                            })
                        }
                    };
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = ov.kind;
                    ov.kind = want;
                    return Ok(old != ov.kind);
                }
                _ => return Err(UpdateError::NotWritable(field)),
            }
        }

        return Err(UpdateError::NotWritable(field));
    }

    // ── 房间列表整体（新增 / 删除房间） ─────────────────────
    if path.matches(&[("rooms", false)]) {
        let parsed: Vec<vigilrec_config::RoomConfig> = serde_json::from_value(value.clone())
            .map_err(|e| UpdateError::BadValue {
                field,
                msg: format!("房间列表解析失败：{e}"),
            })?;
        let old = std::mem::replace(&mut cfg.rooms, parsed);
        return Ok(old != cfg.rooms);
    }

    Err(UpdateError::NotWritable(field))
}

/// 字符串取值（转 owned）。
fn as_str_owned(field: &str, v: &Value) -> Result<String, UpdateError> {
    Ok(as_str(field, v)?.to_string())
}

/// 配置编辑器：全局写锁 + 乐观锁版本 + 落盘。
///
/// 锁的粒度是**整次「读-改-校验-落盘」**而不是只锁内存改值：两次并发 PUT 若只
/// 锁改值，A 落盘时读到的可能是 B 改后的内存（`save` 内部又读一次快照），于是
/// 两次落盘写出同一个版本、丢掉一次修改。`16§12.3` 要求的
/// `CONFIG_FILE_LOCK` 就是这个语义。
pub struct ConfigEditor {
    store: Arc<ConfigStore>,
    lock: parking_lot::Mutex<()>,
    version: parking_lot::Mutex<VersionGuard>,
}

impl std::fmt::Debug for ConfigEditor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印配置内容：`Config` 含凭据明文（红线 5），`{:?}` 一旦落到日志
        // 就等于把 token 写进日志文件。只暴露路径与版本号。
        f.debug_struct("ConfigEditor")
            .field("path", &self.store.path())
            .field("version", &self.version())
            .finish()
    }
}

impl ConfigEditor {
    /// 用配置仓库构造。
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self {
            store,
            lock: parking_lot::Mutex::new(()),
            version: parking_lot::Mutex::new(VersionGuard::new()),
        }
    }

    /// 当前版本。
    pub fn version(&self) -> u64 {
        self.version.lock().current()
    }

    /// 已分配到的最高版本（含尚未落盘的）。
    pub fn allocated(&self) -> u64 {
        self.version.lock().allocated()
    }

    /// 配置仓库。
    pub fn store(&self) -> &Arc<ConfigStore> {
        &self.store
    }

    /// 应用一次单字段更新：校验 → 改内存 → `validate` → 落盘 → 换快照。
    ///
    /// 顺序不能换：**先 `validate` 再落盘**，否则非法配置（如 `container=ts`）
    /// 会先写进文件、再被拒，下次启动直接起不来；而 `validate` 不过时内存里的
    /// `Config` 已被改过，所以这里在克隆上改、校验通过才提交。
    pub fn update(&self, req: &FieldUpdate) -> Result<UpdateOutcome, UpdateError> {
        let path = FieldPath::parse(&req.field)?;
        let _guard = self.lock.lock();

        let current = self.store.load_full();
        let now_version = self.version.lock().current();
        if let Some(submitted) = req.version {
            if submitted != now_version {
                return Err(UpdateError::VersionConflict {
                    submitted,
                    current: now_version,
                });
            }
        }

        let mut next = (*current).clone();
        let changed = apply_update(&mut next, &path, &req.value)?;
        if !changed {
            // 值没变：不取号、不落盘、不广播。取号会让其它客户端的乐观锁无端失败。
            return Ok(UpdateOutcome {
                changed: false,
                version: now_version,
                field: path.render(),
            });
        }

        // 归一化 + 校验（与热重载同一套规则，避免「接口能写进配置加载会拒的值」）
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: path.render(),
            msg: e.to_string(),
        })?;

        let new_version = self.version.lock().bump();
        self.store.swap(next);
        self.store
            .save()
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: path.render(),
        })
    }

    /// 在全局锁内对整份配置做一次结构性改动（房间增删、批量改）。
    ///
    /// **为什么不复用 `update`**：`update` 只认白名单字段路径，而「新增一个房间」
    /// 是往 `Vec` 里推元素、没有稳定的字段路径可写（`rooms[3]` 在并发删除下会指到
    /// 别的房间）。房间增删必须有「读-改-写」在同一把锁里完成。
    ///
    /// 顺序与 `update` 一致：克隆上改 → `normalize` → `validate` → 取号 → 落盘。
    /// `f` 返回 `false` 表示没改动，此时**不取号也不落盘**。
    pub fn mutate<F>(&self, f: F) -> Result<UpdateOutcome, UpdateError>
    where
        F: FnOnce(&mut Config) -> Result<bool, UpdateError>,
    {
        let _guard = self.lock.lock();
        let current = self.store.load_full();
        let now_version = self.version.lock().current();
        let mut next = (*current).clone();
        if !f(&mut next)? {
            return Ok(UpdateOutcome {
                changed: false,
                version: now_version,
                field: "*".into(),
            });
        }
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        let new_version = self.version.lock().bump();
        self.store.swap(next);
        self.store
            .save()
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }

    /// 从磁盘重读配置并替换（文件监听热重载用，`04§12.2`）。
    ///
    /// 与 [`Self::replace`] 的两点差别，都是为了让「手改文件」这条路自洽：
    ///
    /// 1. **不落盘**。文件里已经是这份内容，再 `save()` 一遍只会刷新 mtime，
    ///    watcher 随即再收到一次事件。虽然下一轮会因为「快照已相等」直接返回，
    ///    但每改一次配置都多绕一圈，日志里全是重复的热重载记录。
    /// 2. **解析/校验失败时保留旧快照**并返回错误。手改文件没有前端校验兜着，
    ///    写错一个缩进的概率远高于走接口；这种时候必须让服务继续用旧配置跑，
    ///    而不是把运行态改坏。
    ///
    /// 相等时返回 `changed: false` 且**不取号**——这是打断「保存→监听→再保存」
    /// 自触发环的关键：程序自己 `save()` 触发的那次回调，读回来必然与快照相等。
    pub fn replace_from_disk(&self) -> Result<UpdateOutcome, UpdateError> {
        let _guard = self.lock.lock();
        let mut next =
            vigilrec_config::load(self.store.path()).map_err(|e| UpdateError::BadValue {
                field: "*".into(),
                msg: format!("读取配置文件失败：{e}"),
            })?;
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        // 比较用**规范化后的当前快照**：`ConfigStore` 的初值可能来自
        // `ConfigStore::from_config(path, cfg)`（调用方手搭的 `Config`，未必
        // 走过 `normalize`）。拿未规范化的副本直接比会误判「有变更」，于是
        // 每次回声都多推一个版本号、多跑一轮代理重建。
        let mut current = (*self.store.load_full()).clone();
        current.normalize();
        let changed = current != next;
        if !changed {
            return Ok(UpdateOutcome {
                changed: false,
                version: self.version.lock().current(),
                field: "*".into(),
            });
        }
        let new_version = self.version.lock().bump();
        self.store.swap(next);
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }

    /// 用整份新配置替换（`PUT /api/config` 与 `PUT /api/raw-config` 用）。
    pub fn replace(&self, cfg: Config) -> Result<UpdateOutcome, UpdateError> {
        let _guard = self.lock.lock();
        let mut next = cfg;
        next.normalize();
        next.validate().map_err(|e| UpdateError::BadValue {
            field: "*".into(),
            msg: e.to_string(),
        })?;
        // 比较用**规范化后的当前快照**：`ConfigStore` 的初值可能来自
        // `ConfigStore::from_config(path, cfg)`（调用方手搭的 `Config`，未必
        // 走过 `normalize`）。拿未规范化的副本直接比会误判「有变更」，于是
        // 每次回声都多推一个版本号、多跑一轮代理重建。
        let mut current = (*self.store.load_full()).clone();
        current.normalize();
        let changed = current != next;
        if !changed {
            return Ok(UpdateOutcome {
                changed: false,
                version: self.version.lock().current(),
                field: "*".into(),
            });
        }
        let new_version = self.version.lock().bump();
        self.store.swap(next);
        self.store
            .save()
            .map_err(|e| UpdateError::Save(e.to_string()))?;
        self.version.lock().accept(new_version);
        Ok(UpdateOutcome {
            changed: true,
            version: new_version,
            field: "*".into(),
        })
    }
}

/// 一次更新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// 是否真的改动（false = 值相同，未落盘未广播）。
    pub changed: bool,
    /// 更新后的版本号。
    pub version: u64,
    /// 实际改动的字段路径。
    pub field: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use vigilrec_config::RoomConfig;

    fn cfg_with_rooms() -> Config {
        let mut platforms = std::collections::BTreeMap::new();
        platforms.insert(
            "baoyu".to_string(),
            vigilrec_config::PlatformConfig {
                enabled: true,
                ..Default::default()
            },
        );
        Config {
            rooms: vec![
                RoomConfig {
                    platform: "twitch".into(),
                    url: "https://twitch.tv/a".into(),
                    name: "a".into(),
                    ..Default::default()
                },
                RoomConfig {
                    platform: "twitch".into(),
                    url: "https://twitch.tv/b".into(),
                    name: "b".into(),
                    important: true,
                    ..Default::default()
                },
            ],
            platforms_cfg: platforms,
            ..Default::default()
        }
    }

    fn store() -> (Arc<ConfigStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        let store = Arc::new(ConfigStore::from_config(path, cfg_with_rooms()));
        (store, dir)
    }

    #[test]
    fn path_parsing_accepts_documented_shapes() {
        let p = FieldPath::parse("recorder.interval").unwrap();
        assert_eq!(p.render(), "recorder.interval");
        let p = FieldPath::parse("rooms[2].enabled").unwrap();
        assert_eq!(p.segments[0].1, Some(2));
        assert_eq!(p.render(), "rooms[2].enabled");
        let p = FieldPath::parse("platforms_cfg.baoyu.enabled").unwrap();
        assert_eq!(p.matches_platform("enabled").as_deref(), Some("baoyu"));
        assert_eq!(p.matches_platform("use_proxy"), None);
        assert_eq!(p.render(), "platforms_cfg.baoyu.enabled");
    }

    /// 分腿认证路径必须能被 `matches_proxy_auth` 认出来，且只认四腿两槽。
    ///
    /// 这条容易写错的地方是段数：`net.proxy_auth.api.password` 是四段，而
    /// `matches` 系列方法都按段数精确匹配，多一个 `.extra` 就会静默落到
    /// 「未知字段」，前端只看到「字段不可写」而不知道为什么。
    #[test]
    fn proxy_auth_paths_resolve_to_leg_and_slot() {
        let p = FieldPath::parse("net.proxy_auth.api.password").unwrap();
        assert_eq!(
            p.matches_proxy_auth(),
            Some(("api".to_string(), "password".to_string()))
        );
        let p = FieldPath::parse("net.proxy_auth.browse.username").unwrap();
        assert_eq!(
            p.matches_proxy_auth(),
            Some(("browse".to_string(), "username".to_string()))
        );
        for bad in [
            "net.proxy_auth.direct.password",   // 腿名不在四腿内
            "net.proxy_auth.api.token",         // 槽名不对
            "net.proxy_auth.api",               // 段数不足
            "net.proxy_auth.api.password.deep", // 段数过多
            "net.proxies.api",                  // 完全不同的路径
        ] {
            let p = FieldPath::parse(bad).unwrap();
            assert_eq!(p.matches_proxy_auth(), None, "{bad} 不该被认成认证路径");
        }
    }

    /// 分腿认证的掩码回写必须是 no-op。
    ///
    /// `/api/config` 把已存密码吐成 `***`，用户没动它就点保存时前端会原样
    /// 回传。若不拦，真实密码会被三个星号覆盖——这个 bug 在凭据类字段上
    /// 反复出现过（`mouflon.auth_token` 同款），所以单独钉一条。
    #[test]
    fn proxy_auth_masked_writeback_is_noop() {
        let mut cfg = cfg_with_rooms();
        cfg.net.proxy_auth.cdn.password = "real-secret".into();
        let p = FieldPath::parse("net.proxy_auth.cdn.password").unwrap();
        let changed = apply_update(&mut cfg, &p, &json!("***")).unwrap();
        assert!(!changed, "掩码回写不该被当成改动");
        assert_eq!(cfg.net.proxy_auth.cdn.password, "real-secret");
        // 真值仍然可以正常写入
        let changed = apply_update(&mut cfg, &p, &json!("new-secret")).unwrap();
        assert!(changed);
        assert_eq!(cfg.net.proxy_auth.cdn.password, "new-secret");
    }

    /// 兜底策略是枚举：`direct` / `fail` 之外必须报错，且错误要带字段名。
    ///
    /// 不带 `field` 的话前端只能弹「配置非法」，用户在一屏 40 个字段里
    /// 找不到是哪一项。
    #[test]
    fn proxy_fallback_rejects_unknown_value() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("net.proxy_fallback").unwrap();
        let err = apply_update(&mut cfg, &p, &json!("retry")).unwrap_err();
        match err {
            UpdateError::BadValue { field, msg } => {
                assert_eq!(field, "net.proxy_fallback");
                assert!(msg.contains("direct"), "错误信息要说明合法值：{msg}");
            }
            other => panic!("期望 BadValue，实际 {other:?}"),
        }
        let ok = apply_update(&mut cfg, &p, &json!("fail")).unwrap();
        assert!(ok);
        assert_eq!(cfg.net.proxy_fallback, "fail");
    }

    /// 备份代理列表里的空串必须被剔掉。
    ///
    /// 前端「加一行」按钮会留下空行；如果空串进列表，`proxy/status` 的
    /// `backups` 计数就会显示「2 条」而实际只有 1 条可用。
    #[test]
    fn proxy_backups_drops_blank_entries() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("net.proxy_backups").unwrap();
        apply_update(
            &mut cfg,
            &p,
            &json!(["socks5://127.0.0.1:1081", "", "  ", "http://10.0.0.2:8080"]),
        )
        .unwrap();
        assert_eq!(
            cfg.net.proxy_backups,
            vec!["socks5://127.0.0.1:1081", "http://10.0.0.2:8080"]
        );
    }

    #[test]
    fn path_parsing_rejects_garbage() {
        for bad in ["", "a..b", "rooms[", "rooms[x]", "a.b.", "[0]", "a.b*"] {
            assert!(
                matches!(FieldPath::parse(bad), Err(UpdateError::BadPath(_))),
                "应拒绝 {bad:?}"
            );
        }
    }

    #[test]
    fn room_field_updates() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("rooms[1].enabled").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(false)).unwrap());
        assert!(!cfg.rooms[1].is_enabled());
        // 再写同值 → 未改动
        assert!(!apply_update(&mut cfg, &p, &json!(false)).unwrap());
        let p = FieldPath::parse("rooms[0].important").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
        assert!(cfg.rooms[0].important);
    }

    #[test]
    fn room_profile_empty_becomes_none() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("rooms[0].profile").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!("nsfw")).unwrap());
        assert_eq!(cfg.rooms[0].profile.as_deref(), Some("nsfw"));
        assert!(apply_update(&mut cfg, &p, &json!("")).unwrap());
        assert!(cfg.rooms[0].profile.is_none());
    }

    #[test]
    fn room_index_out_of_range_is_reported() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("rooms[9].enabled").unwrap();
        let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        assert!(err.to_string().contains("越界"));
    }

    /// 出厂配置 `platforms_cfg` 是空表，第一次点开平台必须能写进去。
    ///
    /// 早先这里直接 `get_mut`，于是「界面上列得出抖音，但一保存就报未知平台」——
    /// 平台在能力矩阵里存在，只是配置里还没实例化。
    #[test]
    fn platform_entry_is_created_on_first_write() {
        let mut cfg = cfg_with_rooms();
        cfg.platforms_cfg.clear();
        let p = FieldPath::parse("platforms_cfg.douyin.enabled").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
        assert!(cfg.platforms_cfg["douyin"].enabled);
        // 矩阵声明过的 extra 字段同样能创建后写入。
        let p = FieldPath::parse("platforms_cfg.douyin.quality").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!("origin")).unwrap());
        assert_eq!(cfg.platforms_cfg["douyin"].extra["quality"], "origin");
        // 矩阵里没有的平台仍然拒绝，不能凭一次 PUT 塞任意 key。
        let p = FieldPath::parse("platforms_cfg.ghost.enabled").unwrap();
        let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
        assert!(err.to_string().contains("未知平台"));
    }

    #[test]
    fn platform_field_updates() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("platforms_cfg.baoyu.enabled").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(false)).unwrap());
        assert!(!cfg.platforms_cfg["baoyu"].enabled);
        let p = FieldPath::parse("platforms_cfg.ghost.enabled").unwrap();
        let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
        assert!(err.to_string().contains("未知平台"));
    }

    #[test]
    fn global_settings_update_and_validate() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("recorder.interval").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(45)).unwrap());
        assert_eq!(cfg.recorder.interval, 45);
        let p = FieldPath::parse("net.browser_profile").unwrap();
        let err = apply_update(&mut cfg, &p, &json!("netscape")).unwrap_err();
        assert!(err.to_string().contains("chrome"));
    }

    /// `mouflon.auth_token` 可写，但**掩码回写必须静默无操作**。
    ///
    /// 这条守的是「改 Worker token 时不会把自己锁在门外」：`GET /api/config`
    /// 走 `masked()`，前端拿到 `***`，原样提交回来若被当真值就会把 token
    /// 覆盖成星号，之后每次同步都 401 且日志里只有「Worker 返回状态 401」。
    #[test]
    fn mouflon_auth_token_is_writable_but_masked_writeback_is_noop() {
        let mut cfg = cfg_with_rooms();
        cfg.mouflon.auth_token = "real-token".into();
        let p = FieldPath::parse("mouflon.auth_token").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!("new-token")).unwrap());
        assert_eq!(cfg.mouflon.auth_token, "new-token");
        // 同值不取版本号
        assert!(!apply_update(&mut cfg, &p, &json!("new-token")).unwrap());
        // 掩码回写被忽略，原值不动
        assert!(!apply_update(&mut cfg, &p, &json!("***")).unwrap());
        assert_eq!(cfg.mouflon.auth_token, "new-token");
    }

    #[test]
    fn unknown_field_is_not_writable() {
        let mut cfg = cfg_with_rooms();
        // 平台凭据**可写**（前端 `PlatformConfigModal` 用同一套控件渲染，
        // 不许写就只能手改 config.yml，违反「配置只有一个入口」）；
        // 真正的只读凭据是服务端自用的 token——它们没有对应的前端控件，
        // 也不该被任何 UI 覆写。`extra` 仍未开白名单。
        for field in [
            "agora.token",
            "mtproto.api_hash",
            "platforms_cfg.baoyu.extra.preferred_resolution",
        ] {
            let p = FieldPath::parse(field).unwrap();
            let err = apply_update(&mut cfg, &p, &json!("leak")).unwrap_err();
            assert_eq!(err.code(), "config.not_writable", "{field} 必须被拒");
            assert_eq!(err.status(), 403);
        }
    }

    /// 聚合平台子平台代理覆盖：`{子平台号: bool}` 必须可写（前端「子平台代理」
    /// 弹窗整体提交），键与值都要校验。
    #[test]
    fn sub_proxies_is_writable_and_validated() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("platforms_cfg.baoyu.sub_proxies").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!({ "383": true })).unwrap());
        assert_eq!(
            cfg.platforms_cfg["baoyu"].sub_proxies.get("383"),
            Some(&true)
        );
        // 同值不取版本号
        assert!(!apply_update(&mut cfg, &p, &json!({ "383": true })).unwrap());
        // 值必须是布尔
        assert!(apply_update(&mut cfg, &p, &json!({ "383": "yes" })).is_err());
        // 键必须是子平台编号（纯数字）
        let err = apply_update(&mut cfg, &p, &json!({ "not-a-plat": true })).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        // 非法提交不得改动原值
        assert_eq!(
            cfg.platforms_cfg["baoyu"].sub_proxies.get("383"),
            Some(&true)
        );
    }

    #[test]
    fn wrong_value_type_is_reported() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("recorder.interval").unwrap();
        let err = apply_update(&mut cfg, &p, &json!("45")).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
    }

    /// HLS 判停三阈值可写（`record.empty_round_limit` / `pending_limit` / `segment_fail_limit`）。
    #[test]
    fn record_stop_thresholds_are_writable() {
        let mut cfg = cfg_with_rooms();
        for (field, want) in [
            ("record.empty_round_limit", 3_i64),
            ("record.pending_limit", 7),
            ("record.segment_fail_limit", 2),
        ] {
            let p = FieldPath::parse(field).unwrap();
            apply_update(&mut cfg, &p, &json!(want)).unwrap();
        }
        assert_eq!(cfg.record.empty_round_limit, 3);
        assert_eq!(cfg.record.pending_limit, 7);
        assert_eq!(cfg.record.segment_fail_limit, 2);
    }

    /// FLV 三参数可写，且拒绝负值/非整数（0 = 沿用内置默认）。
    #[test]
    fn flv_tuning_fields_are_writable_with_validation() {
        let mut cfg = cfg_with_rooms();
        for (field, want) in [
            ("recorder.flv.rw_timeout_sec", 12_i64),
            ("recorder.flv.buf_size_kb", 96),
            ("recorder.flv.reconnect_delay_max", 8),
        ] {
            let p = FieldPath::parse(field).unwrap();
            assert!(apply_update(&mut cfg, &p, &json!(want)).unwrap());
        }
        assert_eq!(cfg.recorder.flv.rw_timeout_sec, 12);
        assert_eq!(cfg.recorder.flv.buf_size_kb, 96);
        assert_eq!(cfg.recorder.flv.reconnect_delay_max, 8);
        // 0 合法：表示沿用内置默认。
        let p = FieldPath::parse("recorder.flv.rw_timeout_sec").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(0)).unwrap());
        // 负值拒绝。
        let err = apply_update(&mut cfg, &p, &json!(-1)).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        // 非整数拒绝。
        let err = apply_update(&mut cfg, &p, &json!("15")).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
    }

    /// 全局录制参数可写：启动闸门 / 最小有效体积 / CDN 加速倍数。
    #[test]
    fn recorder_global_tuning_fields_are_writable() {
        let mut cfg = cfg_with_rooms();
        for (field, want) in [
            ("recorder.start_gate_seconds", 5_i64),
            ("recorder.min_file_size_mb", 2),
            ("recorder.stall_err_divisor", 4),
        ] {
            let p = FieldPath::parse(field).unwrap();
            assert!(apply_update(&mut cfg, &p, &json!(want)).unwrap());
        }
        assert_eq!(cfg.recorder.start_gate_seconds, 5);
        assert_eq!(cfg.recorder.min_file_size_mb, 2);
        assert_eq!(cfg.recorder.stall_err_divisor, 4);
        let p = FieldPath::parse("recorder.stall_err_divisor").unwrap();
        let err = apply_update(&mut cfg, &p, &json!(-1)).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
    }

    /// 告警整体替换：掩码按同下标沿用旧值，未知渠道类型拒绝。
    #[test]
    fn alert_config_replaces_and_preserves_masked_secrets() {
        let mut cfg = cfg_with_rooms();
        cfg.alert.webhook = "https://real/hook".into();
        cfg.alert.channels = vec![vigilrec_config::AlertChannel {
            kind: "telegram".into(),
            url: "https://api.telegram.org/botREAL".into(),
            extra: "chat=1".into(),
        }];
        let p = FieldPath::parse("alert").unwrap();
        let value = json!({
            "webhook": "***",
            "min_interval": 60,
            "notify_on": ["disk_low"],
            "channels": [{ "kind": "telegram", "url": "***", "extra": "***" }],
        });
        assert!(apply_update(&mut cfg, &p, &value).unwrap());
        assert_eq!(cfg.alert.webhook, "https://real/hook");
        assert_eq!(cfg.alert.min_interval, 60);
        assert_eq!(cfg.alert.notify_on, vec!["disk_low"]);
        assert_eq!(
            cfg.alert.channels[0].url,
            "https://api.telegram.org/botREAL"
        );
        assert_eq!(cfg.alert.channels[0].extra, "chat=1");

        let bad = json!({
            "webhook": "",
            "min_interval": 0,
            "notify_on": [],
            "channels": [{ "kind": "nope", "url": "x", "extra": "" }],
        });
        let err = apply_update(&mut cfg, &p, &bad).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
    }

    /// 「管道」页逐项开关：`pipeline.stages[i].enabled` 可写，越界报错。
    #[test]
    fn pipeline_stage_toggle_is_writable() {
        let mut cfg = cfg_with_rooms();
        cfg.pipeline.stages = vec![
            vigilrec_config::PipelineStage {
                name: "gen_srt".into(),
                enabled: Some(false),
                options: None,
            },
            vigilrec_config::PipelineStage {
                name: "emby_metadata".into(),
                enabled: Some(true),
                options: None,
            },
        ];
        let p = FieldPath::parse("pipeline.stages[0].enabled").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(true)).unwrap());
        assert_eq!(cfg.pipeline.stages[0].enabled, Some(true));
        // 同值不取版本号
        assert!(!apply_update(&mut cfg, &p, &json!(true)).unwrap());
        let p = FieldPath::parse("pipeline.stages[9].enabled").unwrap();
        let err = apply_update(&mut cfg, &p, &json!(true)).unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
    }

    /// 管道阶段参数：只允许内建节点消费的四个键，类型/越界都要拒绝。
    #[test]
    fn pipeline_stage_options_are_writable() {
        let mut cfg = cfg_with_rooms();
        cfg.pipeline.stages = vec![vigilrec_config::PipelineStage {
            name: "extract_cover".into(),
            enabled: Some(true),
            options: None,
        }];
        for (field, value) in [
            ("pipeline.stages[0].options.at_sec", json!(3.5)),
            ("pipeline.stages[0].options.codec", json!("libmp3lame")),
            ("pipeline.stages[0].options.bitrate", json!("192k")),
            ("pipeline.stages[0].options.keep_original", json!(true)),
        ] {
            let p = FieldPath::parse(field).unwrap();
            assert!(apply_update(&mut cfg, &p, &value).unwrap(), "{field}");
        }
        let opts = cfg.pipeline.stages[0].options.as_ref().unwrap();
        assert_eq!(opts.get("at_sec"), Some(&serde_yaml::Value::from(3.5)));
        assert_eq!(
            opts.get("codec"),
            Some(&serde_yaml::Value::String("libmp3lame".into()))
        );
        assert_eq!(
            opts.get("bitrate"),
            Some(&serde_yaml::Value::String("192k".into()))
        );
        assert_eq!(
            opts.get("keep_original"),
            Some(&serde_yaml::Value::Bool(true))
        );
        // 未知键、越界、负值、类型错误全部拒绝。
        let p = FieldPath::parse("pipeline.stages[0].options.unknown").unwrap();
        assert!(matches!(
            apply_update(&mut cfg, &p, &json!(1)),
            Err(UpdateError::BadPath(_))
        ));
        let p = FieldPath::parse("pipeline.stages[9].options.at_sec").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(1)).is_err());
        let p = FieldPath::parse("pipeline.stages[0].options.at_sec").unwrap();
        assert!(apply_update(&mut cfg, &p, &json!(-1)).is_err());
        assert!(apply_update(&mut cfg, &p, &json!("3.5")).is_err());
    }

    #[test]
    fn rooms_wholesale_replace() {
        let mut cfg = cfg_with_rooms();
        let p = FieldPath::parse("rooms").unwrap();
        let value = json!([{ "platform": "twitch", "url": "https://twitch.tv/c", "name": "c" }]);
        assert!(apply_update(&mut cfg, &p, &value).unwrap());
        assert_eq!(cfg.rooms.len(), 1);
        assert_eq!(cfg.rooms[0].name, "c");
    }

    #[test]
    fn editor_commits_and_persists() {
        let (store, dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let outcome = editor
            .update(&FieldUpdate {
                field: "recorder.interval".into(),
                value: json!(33),
                version: None,
            })
            .unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.version, 1);
        assert_eq!(store.load_full().recorder.interval, 33);
        // 落盘可重新加载
        let text = std::fs::read_to_string(dir.path().join("config.yml")).unwrap();
        assert!(text.contains("interval: 33"), "落盘内容: {text}");
    }

    #[test]
    fn editor_skips_write_when_value_unchanged() {
        let (store, _dir) = store();
        let editor = ConfigEditor::new(store);
        let before = editor.version();
        let outcome = editor
            .update(&FieldUpdate {
                field: "recorder.interval".into(),
                value: json!(20), // 默认值就是 20
                version: None,
            })
            .unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.version, before, "未改动不取号");
    }

    #[test]
    fn editor_rejects_stale_version() {
        let (store, _dir) = store();
        let editor = ConfigEditor::new(store);
        editor
            .update(&FieldUpdate {
                field: "recorder.interval".into(),
                value: json!(30),
                version: None,
            })
            .unwrap();
        let err = editor
            .update(&FieldUpdate {
                field: "recorder.interval".into(),
                value: json!(40),
                version: Some(0),
            })
            .unwrap_err();
        assert!(matches!(err, UpdateError::VersionConflict { .. }));
        assert_eq!(err.status(), 409);
    }

    #[test]
    fn editor_rejects_value_that_fails_validation() {
        let (store, _dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let err = editor
            .update(&FieldUpdate {
                field: "output.staging".into(),
                value: json!("  "),
                version: None,
            })
            .unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        // 内存快照未被污染
        assert_ne!(store.load_full().output.staging.trim(), "");
    }

    #[test]
    fn replace_from_disk_picks_up_manual_edit_without_writing_back() {
        let (store, dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let path = dir.path().join("config.yml");
        // 模拟用户手改：直接改文件，不经任何接口。
        let mut on_disk = (*store.load_full()).clone();
        on_disk.recorder.interval = 47;
        vigilrec_config::save(&on_disk, &path).unwrap();
        let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();

        let out = editor.replace_from_disk().unwrap();
        assert!(out.changed);
        assert_eq!(out.version, 1, "热重载要推进版本号，否则前端乐观锁永远 409");
        assert_eq!(store.load_full().recorder.interval, 47);

        // **不落盘**：文件 mtime 不该被这次热重载刷新，否则 watcher 会被自己
        // 的回写再触发一轮（虽然下一轮会因「相等」直接返回，但日志全是噪音）。
        let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "热重载不该回写配置文件");
    }

    #[test]
    fn replace_from_disk_is_noop_when_file_matches_snapshot() {
        let (store, dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let path = dir.path().join("config.yml");
        vigilrec_config::save(&store.load_full(), &path).unwrap();
        // 程序自己 `save()` 触发的回声：文件内容与快照一致，必须报未变更。
        let before = editor.version();
        let out = editor.replace_from_disk().unwrap();
        assert!(!out.changed, "内容相同必须报未变更");
        assert_eq!(out.version, before, "未变更不取号——这是打断自触发环的关键");
    }

    #[test]
    fn replace_from_disk_keeps_old_snapshot_on_broken_yaml() {
        let (store, dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let path = dir.path().join("config.yml");
        // 手改最容易错的地方：缩进写坏。
        std::fs::write(&path, "rpc:\n  bind: [oops\n").unwrap();

        let err = editor.replace_from_disk().unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        // 旧快照仍在用：手改写错不该把运行态改坏。
        assert_eq!(store.load_full().recorder.interval, 20);
        assert_eq!(editor.version(), 0, "失败不取号");
    }

    #[test]
    fn replace_from_disk_rejects_invalid_config() {
        let (store, dir) = store();
        let editor = ConfigEditor::new(store.clone());
        // 语法合法但语义非法：空 staging 过不了 `validate`。
        let mut on_disk = (*store.load_full()).clone();
        on_disk.output.staging = "   ".into();
        vigilrec_config::save(&on_disk, dir.path().join("config.yml")).unwrap();

        let err = editor.replace_from_disk().unwrap_err();
        assert_eq!(err.code(), "config.bad_value");
        assert_ne!(store.load_full().output.staging.trim(), "");
    }

    #[test]
    fn editor_replace_whole_config() {
        let (store, _dir) = store();
        let editor = ConfigEditor::new(store.clone());
        let mut next = (*store.load_full()).clone();
        next.recorder.interval = 99;
        let outcome = editor.replace(next).unwrap();
        assert!(outcome.changed);
        assert_eq!(store.load_full().recorder.interval, 99);
        // 无变化时不取号
        let same = (*store.load_full()).clone();
        let outcome = editor.replace(same).unwrap();
        assert!(!outcome.changed);
    }

    #[test]
    fn snapshot_masks_credentials_and_limits_events() {
        let mut cfg = cfg_with_rooms();
        cfg.agora.token = "super-secret".into();
        cfg.platforms_cfg.get_mut("baoyu").unwrap().password = "pw123456".into();
        let mut bus = EventBus::new(64);
        for i in 0..(SNAPSHOT_EVENT_LIMIT + 10) {
            let mut e = crate::events::BusEvent::new(
                crate::events::EventLevel::Info,
                crate::events::NotifyCategory::System,
                "k",
                i as i64,
            );
            e.at_ms = i as i64;
            bus.publish(e);
        }
        let snap = build_snapshot(&cfg, Some(&bus), 7);
        assert_eq!(snap.config_version, 7);
        assert_eq!(snap.events.len(), SNAPSHOT_EVENT_LIMIT);
        let settings = snap.settings.to_string();
        assert!(!settings.contains("super-secret"), "凭据不得出现在快照里");
        assert!(!settings.contains("pw123456"));
        let baoyu = snap.platforms.iter().find(|p| p.id == "baoyu").unwrap();
        assert!(baoyu.has_credential, "只给布尔");
        assert_eq!(snap.rooms.len(), 2);
    }

    #[test]
    fn snapshot_without_bus_is_empty_events() {
        let cfg = cfg_with_rooms();
        let snap = build_snapshot(&cfg, None, 0);
        assert!(snap.events.is_empty());
    }

    #[test]
    fn room_view_reports_default_enabled() {
        let cfg = vigilrec_config::RoomConfig::default();
        assert!(RoomView::from_config(&cfg).enabled, "未写 enabled 视为启用");
    }

    #[test]
    fn error_codes_and_statuses_are_stable() {
        assert_eq!(UpdateError::BadPath("x".into()).status(), 400);
        assert_eq!(UpdateError::NotWritable("x".into()).status(), 403);
        assert_eq!(
            UpdateError::BadValue {
                field: "x".into(),
                msg: "y".into()
            }
            .status(),
            400
        );
        assert_eq!(
            UpdateError::VersionConflict {
                submitted: 1,
                current: 2
            }
            .status(),
            409
        );
        assert_eq!(UpdateError::Save("x".into()).status(), 500);
    }

    #[test]
    fn slice_names_match_contract() {
        assert_eq!(SLICE_ROOMS, "rooms");
        assert_eq!(SLICE_PLATFORMS, "platforms");
        assert_eq!(SLICE_SETTINGS, "settings");
        assert_eq!(SLICE_EVENTS, "events");
    }
}
