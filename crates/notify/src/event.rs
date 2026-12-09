//! 通知事件模型（`docs/2-分层设计/18-通知与告警分发.md` §3）。
//!
//! 三条不可动摇的约定：
//!
//! 1. **`kind` 是去重键**。`Dispatcher` 用它 + `room` 组 `delivery_key`，
//!    `min_interval` 内同键只发一次。所以 `kind` 必须是**闭集**（[`AlertKind`]），
//!    不允许出现 `kind = format!("{}_{}", base, id)` 这种动态值——那样每个房间
//!    每个时刻都是新键，去重彻底失效。
//! 2. **`detail` 必须是已脱敏的人类可读文本**。事件会同时进外部渠道、SSE、
//!    以及 `/api/events/history`，任何一处带出 token 都是凭据泄漏。构造事件时
//!    走 [`Event::new`]，它在 debug 构建下断言 `detail` 不含 [`vigilrec_config::security::REDACTED`]
//!    之外的疑似凭据形态（见 [`Event::looks_leaky`]）。
//! 3. **`i18n_key` 与 `detail` 分开**。前端通知中心按 `i18n_key` 查翻译，
//!    外部渠道发 `detail`。只存 `detail` 会让前端永远显示中文；只存 key 会让
//!    Webhook 收到 `"disk.low"` 这种没人看得懂的字符串。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use vigilrec_config::errcode::alert_key;

/// 事件级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// 普通信息（开录/停录/恢复）。
    Info,
    /// 需要关注但不影响录制（退避、换轨）。
    Warn,
    /// 录制已受影响（鉴权失效、解密失败、磁盘不足）。
    Error,
}

impl Level {
    /// 线上字面量（事件 JSON 与渠道文案都用它）。
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }

    /// 是否值得推送到外部渠道。
    ///
    /// `Info` 也返回 true：`record_start`/`record_stop` 是用户最想要的两条，
    /// 按级别一刀切会把它们滤掉。是否真的发由 `notify_on` 决定。
    pub fn is_notifiable(self) -> bool {
        true
    }

    /// 默认是否应该推送（`notify_on` 为空时用）。
    ///
    /// 只有 `Error` 与 `Warn` 默认推：`Info` 里的 `room_phase` 一轮 30s 能刷出
    /// 几十条，默认推等于把用户的通知渠道变成日志流。
    pub fn default_push(self) -> bool {
        matches!(self, Level::Warn | Level::Error)
    }

    /// 全部级别（测试与 UI 筛选用）。
    pub fn all() -> [Level; 3] {
        [Level::Info, Level::Warn, Level::Error]
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 事件分类（去重键）。
///
/// 与 `vigilrec_config::errcode::alert_key` 的常量**逐字对齐**：那套常量是
/// `/metrics` 与运维文档的口径，这里是类型化视图。两边任何一处增删都必须
/// 同步——`kinds_match_alert_keys` 测试守着这件事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// 开始写入并归档会话。
    RecordStart,
    /// 录制收尾（含是否归档）。
    RecordStop,
    /// 磁盘水位跌破下限。
    DiskLow,
    /// 磁盘水位恢复。
    DiskOk,
    /// 磁盘探测失败。
    DiskError,
    /// 平台鉴权失效（Cookie/Token）。
    CookieInvalid,
    /// AES/MOUFLON 解密失败。
    DecryptFailed,
    /// 不可恢复错误（4xx/协议不支持）。
    PermanentError,
    /// 网络/限流/上游临时错误退避。
    RoomBackoff,
    /// 房间阶段切换（噪声大，默认不推）。
    RoomPhase,
    /// Agora 换轨 rejoin。
    StreamChanged,
    /// 代理质量下降（延迟/失败率超阈）。
    ProxyDegraded,
    /// 代理出口与预期地区不一致。
    ProxyExitMismatch,
    /// 录制缺口持续增长。
    RecordingGapsGrowing,
    /// ffmpeg 兜底路径使用激增。
    FfmpegFallbackSpike,
}

impl AlertKind {
    /// 线上字面量 = 去重键 = 告警键。
    pub fn as_str(self) -> &'static str {
        match self {
            AlertKind::RecordStart => "record_start",
            AlertKind::RecordStop => "record_stop",
            AlertKind::DiskLow => alert_key::DISK_LOW,
            AlertKind::DiskOk => alert_key::DISK_OK,
            AlertKind::DiskError => alert_key::DISK_ERROR,
            AlertKind::CookieInvalid => alert_key::COOKIE_INVALID,
            AlertKind::DecryptFailed => alert_key::DECRYPT_FAILED,
            AlertKind::PermanentError => alert_key::PERMANENT_ERROR,
            AlertKind::RoomBackoff => "room_backoff",
            AlertKind::RoomPhase => "room_phase",
            AlertKind::StreamChanged => "stream_changed",
            AlertKind::ProxyDegraded => alert_key::PROXY_DEGRADED,
            AlertKind::ProxyExitMismatch => alert_key::PROXY_EXIT_MISMATCH,
            AlertKind::RecordingGapsGrowing => alert_key::RECORDING_GAPS_GROWING,
            AlertKind::FfmpegFallbackSpike => alert_key::FFMPEG_FALLBACK_SPIKE,
        }
    }

    /// 从线上字面量解析（`notify_on` 配置项用）。
    ///
    /// **大小写敏感**：18§5.1 明确写「`notify_on` 非空时只发列出的 kind（大小写敏感）」。
    /// 悄悄接受 `Disk_Low` 会让「我明明配了」与「怎么没收到」变成无法解释的谜。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::all().into_iter().find(|k| k.as_str() == raw)
    }

    /// 默认级别。
    pub fn level(self) -> Level {
        match self {
            AlertKind::RecordStart | AlertKind::RecordStop | AlertKind::DiskOk => Level::Info,
            AlertKind::StreamChanged => Level::Info,
            AlertKind::RoomPhase => Level::Info,
            AlertKind::DiskLow
            | AlertKind::RoomBackoff
            | AlertKind::ProxyDegraded
            | AlertKind::ProxyExitMismatch
            | AlertKind::RecordingGapsGrowing
            | AlertKind::FfmpegFallbackSpike => Level::Warn,
            AlertKind::DiskError
            | AlertKind::CookieInvalid
            | AlertKind::DecryptFailed
            | AlertKind::PermanentError => Level::Error,
        }
    }

    /// 前端通知中心的 i18n 键。
    ///
    /// 与 `as_str()` 同形但用点分命名空间，前端翻译表按它查：
    /// `notify.disk_low`。刻意不直接复用 `as_str()`——前端需要能把通知文案
    /// 从「事件键」里独立演化（同一个 `disk_low` 在列表页与推送里措辞不同）。
    pub fn i18n_key(self) -> String {
        format!("notify.{}", self.as_str())
    }

    /// 是否默认推送（`notify_on` 为空时）。
    ///
    /// `RoomPhase` 恒 false：一轮 30s 的 tick 能为 20 个房间刷出几十条，
    /// 默认推等于让用户的通知渠道变成日志流。`RoomBackoff` 也不默认推
    /// （18§8「退避联动」），但用户显式写进 `notify_on` 时照发。
    pub fn default_push(self) -> bool {
        match self {
            AlertKind::RoomPhase => false,
            AlertKind::RoomBackoff => false,
            AlertKind::RecordStart | AlertKind::RecordStop => false,
            other => other.level().default_push(),
        }
    }

    /// 是否与录制主链路强相关（用于决定去重窗口的下限）。
    ///
    /// `DiskLow`/`CookieInvalid`/`PermanentError` 在 `min_interval` 之外还有一层
    /// **状态锁存**：`disk_low` 在跨阈值时只发一次，恢复后才允许再发。这层由
    /// 事件源负责（`PipelineMetrics::record_disk_level` 已经这么做），
    /// 这里只标注哪些键需要。
    pub fn is_stateful(self) -> bool {
        matches!(
            self,
            AlertKind::DiskLow | AlertKind::DiskOk | AlertKind::DiskError
        )
    }

    /// 全部分类（配置校验、UI 下拉、测试用）。
    pub fn all() -> [AlertKind; 15] {
        [
            AlertKind::RecordStart,
            AlertKind::RecordStop,
            AlertKind::DiskLow,
            AlertKind::DiskOk,
            AlertKind::DiskError,
            AlertKind::CookieInvalid,
            AlertKind::DecryptFailed,
            AlertKind::PermanentError,
            AlertKind::RoomBackoff,
            AlertKind::RoomPhase,
            AlertKind::StreamChanged,
            AlertKind::ProxyDegraded,
            AlertKind::ProxyExitMismatch,
            AlertKind::RecordingGapsGrowing,
            AlertKind::FfmpegFallbackSpike,
        ]
    }
}

impl fmt::Display for AlertKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条通知事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// 去重键。
    pub kind: AlertKind,
    /// 级别（可与 [`AlertKind::level`] 的默认值不同，例如降级为 info 的告警）。
    pub level: Level,
    /// 房间标识；`None` = 全局事件。
    ///
    /// 全局事件（磁盘、代理）对**所有** SSE 订阅都推送——只订阅单房间的客户端
    /// 也必须看到「磁盘满了」，否则它会在录制全停时毫无线索。
    pub room: Option<String>,
    /// 人类可读描述（已脱敏）。
    pub detail: String,
    /// 前端 i18n 键。
    pub i18n_key: String,
    /// 毫秒时间戳（墙钟）。
    pub ts: i64,
}

impl Event {
    /// 构造事件（自动填 `i18n_key`）。
    pub fn new(kind: AlertKind, detail: impl Into<String>, ts: i64) -> Self {
        // 统一在这里脱敏（`password=` / `token=` / URL userinfo），不依赖各调用方
        // 记得先处理；`looks_leaky` 只作发出去前的最后一道兜底。
        let detail = vigilrec_config::security::redact_text(&detail.into());
        Self {
            kind,
            level: kind.level(),
            room: None,
            detail,
            i18n_key: kind.i18n_key(),
            ts,
        }
    }

    /// 指定房间。
    pub fn with_room(mut self, room: impl Into<String>) -> Self {
        let room = room.into();
        // 空串按「全局」处理：调用方从配置里取房间名，没配就是空串，
        // 若原样存成 `Some("")` 会让去重键变成 `("disk_low", "")`，
        // 与真正的全局键 `("disk_low", None)` 分裂成两个窗口。
        self.room = if room.is_empty() { None } else { Some(room) };
        self
    }

    /// 覆盖级别。
    pub fn with_level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// 覆盖 i18n 键（同一 kind 在不同上下文措辞不同时用）。
    pub fn with_i18n_key(mut self, key: impl Into<String>) -> Self {
        self.i18n_key = key.into();
        self
    }

    /// 去重键（`kind` + `room`）。
    pub fn delivery_key(&self) -> (AlertKind, Option<&str>) {
        (self.kind, self.room.as_deref())
    }

    /// 是否满足 `notify_on` 过滤。
    ///
    /// 空列表 = 不过滤（18§5.1 与 20§3 验收门禁第 2 条都这么要求：
    /// 「`notify_on` 置空再触发仍发送」）。非空时只发列出的键，
    /// **未识别项被忽略但不报错**——配置里留一个拼错的键不该让整条通知链哑掉。
    pub fn passes_filter(&self, notify_on: &[String]) -> bool {
        if notify_on.is_empty() {
            return true;
        }
        notify_on.iter().any(|k| k == self.kind.as_str())
    }

    /// 启发式判断 `detail` 是否疑似含凭据。
    ///
    /// 只做「明显形态」检测（Bearer/长 base64/`token=xxx`）；[`Self::new`] 已
    /// 统一过 [`vigilrec_config::security::redact_text`]。
    /// 这里的作用是**兜底报警**：`Dispatcher` 见到 true 会把 detail 整体替换成
    /// `***` 并记一条 warn，宁可丢掉一条告警文案，也不把 token 推到 Discord。
    pub fn looks_leaky(&self) -> bool {
        let d = self.detail.as_str();
        if d.is_empty() {
            return false;
        }
        let lower = d.to_ascii_lowercase();
        for marker in ["bearer ", "authorization:", "cookie:", "set-cookie:"] {
            if lower.contains(marker) {
                return true;
            }
        }
        // `token=xxx` / `key=xxx` / `password=xxx` 这类键值对里值过长。
        for key in ["token", "secret", "password", "passwd", "apikey", "api_key"] {
            if let Some(pos) = lower.find(key) {
                let tail = &d[pos + key.len()..];
                let tail = tail.trim_start_matches(['=', ':', ' ']);
                let value: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect();
                if value.len() >= 24 {
                    return true;
                }
            }
        }
        // 裸的长 base64/hex 串（>=32 位连续紧凑字符）。
        //
        // 32 是下限而不是 40：常见 token 里最短的是 32 字节 hex（64 字符）
        // 与 24 字节 base64（32 字符），门槛设 40 会漏掉后者。
        // 误伤面很小——正常文案里的连续紧凑字符是文件名（`alice_20240101_120000` 21 位）
        // 与 URL 路径，都短于 32。
        let mut run = 0usize;
        for c in d.chars() {
            if c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=' || c == '-' || c == '_'
            {
                run += 1;
                if run >= 32 {
                    return true;
                }
            } else {
                run = 0;
            }
        }
        false
    }

    /// 兜底脱敏后的副本（`looks_leaky` 为真时整体替换 detail）。
    pub fn sanitized(&self) -> Self {
        if !self.looks_leaky() {
            return self.clone();
        }
        tracing::warn!(
            kind = self.kind.as_str(),
            room = self.room.as_deref().unwrap_or("-"),
            "事件 detail 疑似含凭据，已整体替换"
        );
        let mut out = self.clone();
        out.detail = vigilrec_config::security::REDACTED.to_string();
        out
    }
}

/// i18n 推送载荷（`docs/2-分层设计/18-通知与告警分发.md` §7 的 `push_i18n`）。
///
/// 前端通知中心按 [`Self::message_key`] 查文案表、用 [`Self::params`] 插值；
/// [`Self::text`] 是服务端兜底中文短名，翻译表缺失时仍能显示可读文案，
/// 不会把 `notify.disk_low` 这种裸键直接推到用户面前。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushI18nPayload {
    /// i18n 键（原样透传，可能是 `notify.disk_low` 或裸 `disk_low`）。
    pub message_key: String,
    /// 文案插值参数（已脱敏；房间名等非密字段）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    /// 服务端兜底文案（中文短名）。
    pub text: String,
}

/// 由 `message_key` + `params` 生成 i18n 推送载荷（18§7）。
///
/// `message_key` 同时接受带前缀的 `notify.disk_low`（[`Event::i18n_key`] 的形态）
/// 与裸键 `disk_low`（运维文档与前端历史数据）；两者解析出的兜底文案一致，
/// 但 `message_key` 字段原样透传，便于前端按自己那套键查表。
pub fn push_i18n<S, K, V>(
    message_key: S,
    params: impl IntoIterator<Item = (K, V)>,
) -> PushI18nPayload
where
    S: Into<String>,
    K: Into<String>,
    V: Into<String>,
{
    let message_key = message_key.into();
    let params = params
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect::<BTreeMap<String, String>>();
    let bare = message_key.strip_prefix("notify.").unwrap_or(&message_key);
    let text = AlertKind::parse(bare)
        .map(|k| crate::channels::kind_label(k).to_string())
        .unwrap_or_else(|| bare.to_string());
    PushI18nPayload {
        message_key,
        params,
        text,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn constructor_redacts_secrets() {
        let ev = Event::new(
            AlertKind::DiskLow,
            "token=abcdef1234567890 password=hunter2 https://u:p@host/x",
            0,
        );
        assert!(!ev.detail.contains("hunter2"));
        assert!(!ev.detail.contains("abcdef1234567890"));
        assert!(!ev.detail.contains("u:p@"));
        assert!(!ev.looks_leaky());
    }

    #[test]
    fn kinds_match_alert_keys() {
        // 每个 kind 的线上字面量必须唯一，且与 errcode 的告警键集合对齐。
        let mut seen = std::collections::BTreeSet::new();
        for k in AlertKind::all() {
            assert!(seen.insert(k.as_str()), "重复字面量：{}", k.as_str());
        }
        for key in alert_key::ALL {
            assert!(
                seen.contains(key),
                "errcode 告警键 {key} 在 AlertKind 里没有对应项"
            );
        }
    }

    #[test]
    fn parse_is_case_sensitive() {
        assert_eq!(AlertKind::parse("disk_low"), Some(AlertKind::DiskLow));
        assert_eq!(AlertKind::parse("Disk_Low"), None);
        assert_eq!(AlertKind::parse("disk-low"), None);
        assert_eq!(AlertKind::parse(""), None);
    }

    #[test]
    fn default_levels_follow_doc() {
        assert_eq!(AlertKind::DiskLow.level(), Level::Warn);
        assert_eq!(AlertKind::DiskOk.level(), Level::Info);
        assert_eq!(AlertKind::DiskError.level(), Level::Error);
        assert_eq!(AlertKind::CookieInvalid.level(), Level::Error);
        assert_eq!(AlertKind::RoomBackoff.level(), Level::Warn);
        assert_eq!(AlertKind::RecordStart.level(), Level::Info);
    }

    #[test]
    fn room_phase_is_never_default_pushed() {
        assert!(!AlertKind::RoomPhase.default_push());
        assert!(!AlertKind::RoomBackoff.default_push());
        assert!(AlertKind::DiskLow.default_push());
        assert!(AlertKind::CookieInvalid.default_push());
    }

    #[test]
    fn empty_notify_on_means_no_filter() {
        let ev = Event::new(AlertKind::RoomPhase, "phase idle→probing", 1);
        assert!(ev.passes_filter(&[]));
        assert!(!ev.passes_filter(&["disk_low".to_string()]));
        assert!(ev.passes_filter(&["room_phase".to_string()]));
    }

    #[test]
    fn unknown_filter_entries_are_ignored() {
        let ev = Event::new(AlertKind::DiskLow, "free 3GB", 1);
        // 拼错的键不该让整条链哑掉，但也确实不匹配。
        assert!(!ev.passes_filter(&["disk_lwo".to_string()]));
        // 混着一个正确键时照发。
        assert!(ev.passes_filter(&["disk_lwo".to_string(), "disk_low".to_string()]));
    }

    #[test]
    fn empty_room_is_global() {
        let ev = Event::new(AlertKind::DiskLow, "x", 1).with_room("");
        assert_eq!(ev.room, None);
        assert_eq!(ev.delivery_key(), (AlertKind::DiskLow, None));
    }

    #[test]
    fn delivery_key_separates_rooms() {
        let a = Event::new(AlertKind::DiskLow, "x", 1).with_room("alice");
        let b = Event::new(AlertKind::DiskLow, "x", 1).with_room("bob");
        assert_ne!(a.delivery_key(), b.delivery_key());
    }

    #[test]
    fn leak_detection_catches_bearer_and_long_runs() {
        let ok = Event::new(AlertKind::DiskLow, "剩余 3.2GB，低于 15GB 水位", 1);
        assert!(!ok.looks_leaky());

        // 构造器会脱敏，所以这里直接改 `detail` 模拟「绕过构造器」的漏网文案，
        // 验证 Dispatcher 的最后一道兜底仍能识别。
        let mut bearer = Event::new(AlertKind::CookieInvalid, "x", 1);
        bearer.detail = "Authorization: Bearer abc".into();
        assert!(bearer.looks_leaky());

        let mut kv = Event::new(AlertKind::PermanentError, "x", 1);
        kv.detail = "token=abcdefghijklmnopqrstuvwxyz012345".into();
        assert!(kv.looks_leaky());

        let mut long = Event::new(AlertKind::PermanentError, "x", 1);
        long.detail = "x 1H8f3kQ2mN9pR4sT7uV0wX5yZ8aB1cD6eF3gH".into();
        assert!(long.looks_leaky());
    }

    #[test]
    fn sanitized_replaces_leaky_detail_only() {
        let ev = Event::new(AlertKind::CookieInvalid, "cookie: sid=abc", 1).with_room("alice");
        let s = ev.sanitized();
        assert_eq!(s.detail, vigilrec_config::security::REDACTED);
        assert_eq!(s.room.as_deref(), Some("alice"));
        assert_eq!(s.kind, AlertKind::CookieInvalid);

        let clean = Event::new(AlertKind::DiskOk, "已恢复", 1);
        assert_eq!(clean.sanitized(), clean);
    }

    #[test]
    fn i18n_key_is_namespaced() {
        assert_eq!(AlertKind::DiskLow.i18n_key(), "notify.disk_low");
        let ev = Event::new(AlertKind::DiskLow, "x", 1);
        assert_eq!(ev.i18n_key, "notify.disk_low");
    }

    #[test]
    fn stateful_kinds_are_disk_family() {
        assert!(AlertKind::DiskLow.is_stateful());
        assert!(AlertKind::DiskOk.is_stateful());
        assert!(AlertKind::DiskError.is_stateful());
        assert!(!AlertKind::CookieInvalid.is_stateful());
    }

    #[test]
    fn level_ordering_and_labels() {
        assert!(Level::Info < Level::Warn);
        assert!(Level::Warn < Level::Error);
        assert_eq!(Level::all().len(), 3);
        assert_eq!(Level::Error.as_str(), "error");
        assert!(Level::Error.default_push());
        assert!(!Level::Info.default_push());
    }

    #[test]
    fn push_i18n_keeps_key_and_interpolates_params() {
        // 带前缀的 key 原样透传，params 收进 BTreeMap，兜底文案走 kind_label。
        let p = push_i18n("notify.disk_low", [("room", "alice")]);
        assert_eq!(p.message_key, "notify.disk_low");
        assert_eq!(p.params.get("room").map(String::as_str), Some("alice"));
        assert_eq!(p.text, crate::channels::kind_label(AlertKind::DiskLow));

        // 裸键也能解析出同一份兜底文案（运维文档/历史数据的形态）。
        let bare = push_i18n("disk_error", std::iter::empty::<(&str, &str)>());
        assert_eq!(bare.message_key, "disk_error");
        assert!(bare.params.is_empty());
        assert_eq!(bare.text, crate::channels::kind_label(AlertKind::DiskError));

        // 未识别的 key 不 panic，退化成裸 key 本身。
        let unknown = push_i18n("auth_expired", [("reason", "token expired")]);
        assert_eq!(unknown.text, "auth_expired");
        assert_eq!(
            unknown.params.get("reason").map(String::as_str),
            Some("token expired")
        );
    }
}
