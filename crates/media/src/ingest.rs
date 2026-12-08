//! 收流协议适配层（对齐 `docs/2-分层设计/09-L2.5收流协议适配层.md` §6.1–§6.4）。
//!
//! 三件事：
//! 1. **协议与分段的统一模型**：不管 HLS / FLV / DASH / 私有 UDP，进录制核心的永远是
//!    `SegmentMeta` + 字节，序列号单调递增（§6.3 元数据归一）；
//! 2. **多源聚合与降级**：`SourceCandidate` 按优先级串行尝试，`SourceHealth` 记账，
//!    连败达阈值降级、冷却到期才试回主源、稳定后锁定（§6.4）；
//! 3. **纯逻辑、无 IO**：这里只放类型与判定，真正的打开/下载在 `vigilrec-capture`。
//!    好处是源选择策略能脱离网络单测——这是 24h 无人值守最容易出错的地方。

use crate::flv::FlvHeader;

/// 收流协议种类（§6.1 `StreamProtocol`）。
///
/// `NativeTs` 指裸 TS（无清单），`PrivateUdp` 指平台私有 UDP/RTP 收流（如 Agora）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamProtocol {
    /// HLS（m3u8 清单 + 分片）。
    Hls,
    /// FLV（长连接流）。
    Flv,
    /// DASH（MPD + 分片）。**当前暂缓实现**，类型先占位。
    Dash,
    /// 裸 TS 流（188 字节包）。
    NativeTs,
    /// 平台私有 UDP/RTP（Agora 等）。
    PrivateUdp,
}

impl StreamProtocol {
    /// 稳定标识（事件/日志/前端用）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Flv => "flv",
            Self::Dash => "dash",
            Self::NativeTs => "ts",
            Self::PrivateUdp => "private_udp",
        }
    }

    /// 是否按「清单轮询 + 分片」模型工作。
    pub fn is_playlist_based(&self) -> bool {
        matches!(self, Self::Hls | Self::Dash)
    }

    /// 是否按「长连接 + 连续字节」模型工作。
    pub fn is_streaming(&self) -> bool {
        matches!(self, Self::Flv | Self::NativeTs | Self::PrivateUdp)
    }
}

impl std::fmt::Display for StreamProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 分片负载来源（§6.3 `url_or_bytes`）。
///
/// HLS/DASH 给 URL 让下载引擎去取；FLV/私有 UDP 直接给字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentPayload {
    /// 远端分片地址（下载引擎负责取、解密、落盘）。
    Url(String),
    /// 已经拿到的字节（长连接流、解密后分片、本地文件）。
    Bytes(Vec<u8>),
}

impl SegmentPayload {
    /// 是 URL 形态。
    pub fn is_url(&self) -> bool {
        matches!(self, Self::Url(_))
    }

    /// 字节长度（URL 形态未知则 `None`）。
    pub fn known_len(&self) -> Option<u64> {
        match self {
            Self::Url(_) => None,
            Self::Bytes(b) => Some(b.len() as u64),
        }
    }

    /// URL 形态取其引用。
    pub fn as_url(&self) -> Option<&str> {
        match self {
            Self::Url(u) => Some(u.as_str()),
            Self::Bytes(_) => None,
        }
    }
}

/// 归一后的分段元数据（§6.3）。
///
/// - `seq` 在同一录制会话内**单调递增**，跨协议统一：HLS 用 `EXT-X-MEDIA-SEQUENCE + i`，
///   FLV 用内部计数，DASH 用 `$Number$`；
/// - `is_init` 标记 fMP4 初始化段（`EXT-X-MAP`），它不计入媒体时长；
/// - `duration_ms` 来自清单 `EXTINF`（长连接流按墙钟/时间戳算）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentMeta {
    /// 归一序号（单调递增）。
    pub seq: u64,
    /// 时长（毫秒）；初始化段为 0。
    pub duration_ms: u64,
    /// 是否初始化段（fMP4 `EXT-X-MAP`）。
    pub is_init: bool,
    /// 协议。
    pub protocol: StreamProtocol,
    /// 负载。
    pub payload: SegmentPayload,
}

impl SegmentMeta {
    /// 媒体分片。
    pub fn media(
        seq: u64,
        duration_ms: u64,
        protocol: StreamProtocol,
        payload: SegmentPayload,
    ) -> Self {
        Self {
            seq,
            duration_ms,
            is_init: false,
            protocol,
            payload,
        }
    }

    /// 初始化段（时长恒 0）。
    pub fn init(seq: u64, protocol: StreamProtocol, payload: SegmentPayload) -> Self {
        Self {
            seq,
            duration_ms: 0,
            is_init: true,
            protocol,
            payload,
        }
    }

    /// 时长（秒）。
    pub fn duration_secs(&self) -> f64 {
        self.duration_ms as f64 / 1000.0
    }
}

/// 收流错误（§6.1）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngestError {
    /// 打不开源（握手失败、首个分片/首 tag 失败）。
    #[error("打开源失败：{0}")]
    Open(String),
    /// 清单非法。
    #[error("清单非法：{0}")]
    Playlist(String),
    /// 流已结束（正常下播）。
    #[error("流已结束")]
    Ended,
    /// 被取消。
    #[error("已取消")]
    Cancelled,
    /// 其它传输错误。
    #[error("{0}")]
    Transport(String),
}

impl IngestError {
    /// 是否属于「源本身坏了、该降级」的错误。
    pub fn demotes_source(&self) -> bool {
        matches!(self, Self::Open(_) | Self::Playlist(_) | Self::Transport(_))
    }

    /// 是否属于「正常结束」（不该计失败）。
    pub fn is_normal_end(&self) -> bool {
        matches!(self, Self::Ended | Self::Cancelled)
    }
}

/// 源失败连续多少次触发降级（§6.4.3 `SRC_FAIL_DEMOTE`）。
pub const SRC_FAIL_DEMOTE: u32 = 3;
/// 打开源的超时（毫秒，§6.4.3 `SRC_OPEN_TIMEOUT=15s`）。
pub const SRC_OPEN_TIMEOUT_MS: i64 = 15_000;
/// 降级后的冷却时长（毫秒，默认 300s）。
pub const SRC_DEMOTE_COOLDOWN_MS: i64 = 300_000;
/// 冷却指数翻倍的上限（毫秒，30min）。
pub const SRC_DEMOTE_COOLDOWN_MAX_MS: i64 = 1_800_000;
/// 连续多少个有效分片后锁定当前源（§6.4.2）。
pub const SRC_LOCK_SEGMENTS: u32 = 3;
/// 「半死源」判定：成功吞吐 EWMA 低于此值（字节/分片）即视为不健康。
///
/// 取 8 KiB：正常 2s 分片至少几十 KiB，长期只有几 KB 说明 CDN 半死或限速，
/// 表现为「以为在录、实际卡成幻灯片」（§6.4.3）。
pub const SRC_HALF_DEAD_BYTES: f64 = 8192.0;
/// 成功吞吐 EWMA 的平滑系数（与 CDN 选择器保持一致）。
pub const SRC_EWMA_ALPHA: f64 = 0.3;

/// 单源健康度（§6.4.3）。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceHealth {
    /// 连续失败次数。
    pub consecutive_fail: u32,
    /// 最近一次失败时刻（ms）。
    pub last_fail_at_ms: i64,
    /// 冷却到期时刻（ms），0 表示不在冷却。
    pub cooldown_until_ms: i64,
    /// 成功吞吐 EWMA（字节/分片）。
    pub ewma_ok_bytes: f64,
    /// 已累计的冷却翻倍次数（0 表示还没降级过）。
    pub cooldown_steps: u32,
    /// 累计成功分片数。
    pub ok_segments: u64,
    /// 累计失败次数（不清零，仅供观测）。
    pub total_failures: u64,
}

impl Default for SourceHealth {
    fn default() -> Self {
        Self {
            consecutive_fail: 0,
            last_fail_at_ms: 0,
            cooldown_until_ms: 0,
            ewma_ok_bytes: f64::NAN,
            cooldown_steps: 0,
            ok_segments: 0,
            total_failures: 0,
        }
    }
}

impl SourceHealth {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记一次成功（分片或首字节）。
    pub fn on_success(&mut self, bytes: u64) {
        self.consecutive_fail = 0;
        self.cooldown_until_ms = 0;
        self.ok_segments += 1;
        let v = bytes as f64;
        self.ewma_ok_bytes = if self.ewma_ok_bytes.is_nan() {
            v
        } else {
            SRC_EWMA_ALPHA * v + (1.0 - SRC_EWMA_ALPHA) * self.ewma_ok_bytes
        };
    }

    /// 记一次失败，返回是否已达降级阈值。
    pub fn on_failure(&mut self, now_ms: i64) -> bool {
        self.consecutive_fail += 1;
        self.last_fail_at_ms = now_ms;
        self.total_failures += 1;
        self.consecutive_fail >= SRC_FAIL_DEMOTE
    }

    /// 进入冷却（降级），冷却时长按步数指数翻倍并封顶。
    pub fn demote(&mut self, now_ms: i64) {
        let factor = 1i64.checked_shl(self.cooldown_steps.min(6)).unwrap_or(64);
        let cd = SRC_DEMOTE_COOLDOWN_MS
            .saturating_mul(factor)
            .min(SRC_DEMOTE_COOLDOWN_MAX_MS);
        self.cooldown_until_ms = now_ms.saturating_add(cd);
        self.cooldown_steps = self.cooldown_steps.saturating_add(1);
        self.consecutive_fail = 0;
    }

    /// 冷却是否已到期（可以试回该源）。
    pub fn is_available(&self, now_ms: i64) -> bool {
        self.cooldown_until_ms == 0 || now_ms >= self.cooldown_until_ms
    }

    /// 是否处于冷却。
    pub fn in_cooldown(&self, now_ms: i64) -> bool {
        !self.is_available(now_ms)
    }

    /// 是否「半死」：有数据但吞吐长期过低。
    ///
    /// 未采样（NaN）不算半死——不能因为还没测过就判死刑。
    pub fn is_half_dead(&self) -> bool {
        !self.ewma_ok_bytes.is_nan() && self.ewma_ok_bytes < SRC_HALF_DEAD_BYTES
    }
}

/// 源候选（§6.4.1）。
///
/// **禁止启发式猜格式**：`protocol` 必须由平台适配器显式给出（`StreamPlan` 决定），
/// 不看 URL 后缀猜——聚合平台同一 URL 形态可能 302 到完全不同的封装。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceCandidate {
    /// 协议。
    pub protocol: StreamProtocol,
    /// 地址。
    pub url: String,
    /// 画质标签（平台原始值，用于展示与去重）。
    pub quality: String,
    /// 优先级，**数值越小越优先**。
    pub priority: u8,
    /// 请求头（UA/Referer/Cookie 等）。
    pub headers: Vec<(String, String)>,
    /// 该源的健康度。
    pub health: SourceHealth,
    /// 解密用的 key（AES 或 MOUFLON 的 pkey），无则 `None`。
    pub key_hint: Option<String>,
}

impl SourceCandidate {
    /// 新建（健康度归零）。
    pub fn new(protocol: StreamProtocol, url: impl Into<String>, priority: u8) -> Self {
        Self {
            protocol,
            url: url.into(),
            quality: String::new(),
            priority,
            headers: Vec::new(),
            health: SourceHealth::new(),
            key_hint: None,
        }
    }

    /// 带画质。
    pub fn with_quality(mut self, q: impl Into<String>) -> Self {
        self.quality = q.into();
        self
    }

    /// 带请求头。
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    /// 带解密 key。
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key_hint = Some(key.into());
        self
    }

    /// 标识（事件/日志用）。
    pub fn label(&self) -> String {
        if self.quality.is_empty() {
            format!("{}:{}", self.protocol, self.url)
        } else {
            format!("{}:{}:{}", self.protocol, self.quality, self.url)
        }
    }
}

/// 源切换事件（§6.4.5 `SourceSwitched{from,to,reason,at}`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSwitched {
    /// 切换前源的标识（首次选择时为 `None`）。
    pub from: Option<String>,
    /// 切换后源的标识。
    pub to: String,
    /// 原因（`demote` / `half_dead` / `open_failed` / `restore_primary`）。
    pub reason: String,
    /// 发生时刻（ms）。
    pub at_ms: i64,
}

/// 多源选择与降级管理器（§6.4.2/§6.4.3）。
///
/// 状态机：
/// - 初始按 `priority` 升序（同优先级保持声明顺序，**稳定排序**，不靠哈希）；
/// - 当前源连续失败达 `SRC_FAIL_DEMOTE` 或半死 → 降级到下一个可用源；
/// - 降级源进冷却，冷却到期后**只在下一轮会话/自然断点**才试回（不打断在录的源）；
/// - 稳定产出 `SRC_LOCK_SEGMENTS` 个分片后**锁定**，主源恢复也不中途切换。
#[derive(Debug, Clone)]
pub struct SourceManager {
    sources: Vec<SourceCandidate>,
    active: Option<usize>,
    locked: bool,
    locked_ok: u32,
    switches: Vec<SourceSwitched>,
    /// 并行竞速候选数（0 = 关闭，串行按优先级）。
    race_width: usize,
}

impl SourceManager {
    /// 新建（按优先级稳定排序）。
    pub fn new(mut sources: Vec<SourceCandidate>) -> Self {
        // 稳定排序：同 priority 保留声明顺序（平台给的顺序本身就是可信偏好）
        sources.sort_by_key(|s| s.priority);
        let active = if sources.is_empty() { None } else { Some(0) };
        Self {
            sources,
            active,
            locked: false,
            locked_ok: 0,
            switches: Vec::new(),
            race_width: 0,
        }
    }

    /// 开启并行竞速（前 N 个候选同时 open，第一个出有效字节者胜）。
    pub fn with_race_width(mut self, n: usize) -> Self {
        self.race_width = n;
        self
    }

    /// 并行竞速宽度。
    pub fn race_width(&self) -> usize {
        self.race_width
    }

    /// 全部候选。
    pub fn candidates(&self) -> &[SourceCandidate] {
        &self.sources
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// 当前源。
    pub fn current(&self) -> Option<&SourceCandidate> {
        self.active.and_then(|i| self.sources.get(i))
    }

    /// 当前源下标。
    pub fn active_index(&self) -> Option<usize> {
        self.active
    }

    /// 是否已锁定当前源。
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// 切换历史。
    pub fn switches(&self) -> &[SourceSwitched] {
        &self.switches
    }

    /// 竞速候选列表（含当前源在前）。
    ///
    /// `race_width=0` 时只返回当前源一个，等价串行。
    pub fn race_set(&self) -> Vec<&SourceCandidate> {
        let Some(ai) = self.active else {
            return Vec::new();
        };
        let width = self.race_width.max(1);
        let mut out = Vec::with_capacity(width);
        if let Some(cur) = self.sources.get(ai) {
            out.push(cur);
        }
        for (i, s) in self.sources.iter().enumerate() {
            if out.len() >= width {
                break;
            }
            if i != ai {
                out.push(s);
            }
        }
        out
    }

    /// 记一次成功分片，返回是否刚完成锁定。
    pub fn on_segment_ok(&mut self, bytes: u64, _now_ms: i64) -> bool {
        let Some(ai) = self.active else { return false };
        if let Some(s) = self.sources.get_mut(ai) {
            s.health.on_success(bytes);
        }
        if self.locked {
            return false;
        }
        self.locked_ok += 1;
        if self.locked_ok >= SRC_LOCK_SEGMENTS {
            self.locked = true;
            return true;
        }
        false
    }

    /// 记一次失败，达阈值时自动降级并返回切换事件。
    ///
    /// `reason` 用于事件（`demote` / `half_dead`）。
    pub fn on_failure(&mut self, now_ms: i64, reason: &str) -> Option<SourceSwitched> {
        let ai = self.active?;
        let should = {
            let s = self.sources.get_mut(ai)?;
            s.health.on_failure(now_ms)
        };
        if !should {
            return None;
        }
        self.demote(now_ms, reason)
    }

    /// 主动降级（半死源、打开超时等）。
    ///
    /// 会清空锁定状态——源都换了，锁定前提不成立。
    pub fn demote(&mut self, now_ms: i64, reason: &str) -> Option<SourceSwitched> {
        let ai = self.active?;
        let from = self.sources.get(ai).map(|s| s.label());
        if let Some(s) = self.sources.get_mut(ai) {
            s.health.demote(now_ms);
        }
        self.locked = false;
        self.locked_ok = 0;

        // 选下一个：优先级序里第一个不在冷却的；都不在则取冷却最早到期的（不空转）
        let next = self
            .sources
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ai)
            .find(|(_, s)| s.health.is_available(now_ms))
            .map(|(i, _)| i)
            .or_else(|| {
                self.sources
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != ai)
                    .min_by_key(|(_, s)| s.health.cooldown_until_ms)
                    .map(|(i, _)| i)
            });

        match next {
            Some(ni) => {
                self.active = Some(ni);
                let to = self.sources.get(ni).map(|s| s.label()).unwrap_or_default();
                let ev = SourceSwitched {
                    from,
                    to,
                    reason: reason.to_string(),
                    at_ms: now_ms,
                };
                self.switches.push(ev.clone());
                Some(ev)
            }
            None => {
                // 只有一个源：不切换，仅记账（上层按状态枚举退避）
                None
            }
        }
    }

    /// 冷却到期后试回更高优先级的源（只在会话边界/自然断点调用）。
    ///
    /// 返回切换事件；当前已锁定或更高优先级源仍在冷却则不切。
    pub fn try_restore_primary(&mut self, now_ms: i64) -> Option<SourceSwitched> {
        if self.locked {
            return None;
        }
        let ai = self.active?;
        let cur_prio = self.sources.get(ai)?.priority;
        let better = self
            .sources
            .iter()
            .enumerate()
            .filter(|(i, s)| *i != ai && s.priority < cur_prio && s.health.is_available(now_ms))
            .min_by_key(|(_, s)| s.priority)
            .map(|(i, _)| i)?;
        let from = self.sources.get(ai).map(|s| s.label());
        self.active = Some(better);
        let to = self
            .sources
            .get(better)
            .map(|s| s.label())
            .unwrap_or_default();
        let ev = SourceSwitched {
            from,
            to,
            reason: "restore_primary".to_string(),
            at_ms: now_ms,
        };
        self.switches.push(ev.clone());
        Some(ev)
    }

    /// 显式锁定（例如上层判定当前源是唯一可用源）。
    pub fn lock(&mut self) {
        self.locked = true;
        self.locked_ok = SRC_LOCK_SEGMENTS;
    }

    /// 新录制会话开始时解除锁定（切换源不再受上次会话约束）。
    pub fn unlock(&mut self) {
        self.locked = false;
        self.locked_ok = 0;
    }

    /// 当前源是否「半死」，需要上层主动降级。
    pub fn current_half_dead(&self) -> bool {
        self.current().is_some_and(|s| s.health.is_half_dead())
    }

    /// 所有源是否都不可用（全在冷却）。
    pub fn all_cooling(&self, now_ms: i64) -> bool {
        !self.sources.is_empty() && self.sources.iter().all(|s| s.health.in_cooldown(now_ms))
    }
}

/// FLV 长连接的「首字节校验」：确认拿到的确实是 FLV 而不是错误页。
///
/// 聚合平台在源失效时经常 200 返回 HTML 错误页，直接当流写会把 .flv 写成垃圾。
pub fn verify_flv_head(buf: &[u8]) -> Result<FlvHeader, IngestError> {
    if buf.len() < 9 {
        return Err(IngestError::Open(format!(
            "FLV 头不足 9 字节（收到 {}）",
            buf.len()
        )));
    }
    FlvHeader::parse(buf).map_err(|e| IngestError::Open(format!("非 FLV 流：{e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    fn cand(url: &str, prio: u8) -> SourceCandidate {
        SourceCandidate::new(StreamProtocol::Hls, url, prio)
    }

    #[test]
    fn protocol_classification() {
        assert!(StreamProtocol::Hls.is_playlist_based());
        assert!(!StreamProtocol::Hls.is_streaming());
        assert!(StreamProtocol::Flv.is_streaming());
        assert!(StreamProtocol::NativeTs.is_streaming());
        assert!(StreamProtocol::PrivateUdp.is_streaming());
        assert!(StreamProtocol::Dash.is_playlist_based());
        assert_eq!(StreamProtocol::Hls.as_str(), "hls");
        assert_eq!(StreamProtocol::PrivateUdp.as_str(), "private_udp");
        assert_eq!(format!("{}", StreamProtocol::NativeTs), "ts");
    }

    #[test]
    fn payload_len_semantics() {
        let u = SegmentPayload::Url("https://x/y.ts".into());
        assert!(u.is_url());
        assert_eq!(u.known_len(), None);
        assert_eq!(u.as_url(), Some("https://x/y.ts"));
        let b = SegmentPayload::Bytes(vec![0u8; 42]);
        assert!(!b.is_url());
        assert_eq!(b.known_len(), Some(42));
        assert_eq!(b.as_url(), None);
    }

    #[test]
    fn segment_meta_constructors() {
        let m = SegmentMeta::media(
            7,
            2000,
            StreamProtocol::Hls,
            SegmentPayload::Url("u".into()),
        );
        assert_eq!(m.seq, 7);
        assert!(!m.is_init);
        assert_eq!(m.duration_secs(), 2.0);
        let i = SegmentMeta::init(0, StreamProtocol::Hls, SegmentPayload::Bytes(vec![1]));
        assert!(i.is_init);
        assert_eq!(i.duration_ms, 0);
    }

    #[test]
    fn error_classification() {
        assert!(IngestError::Open("x".into()).demotes_source());
        assert!(IngestError::Transport("x".into()).demotes_source());
        assert!(!IngestError::Ended.demotes_source());
        assert!(IngestError::Ended.is_normal_end());
        assert!(IngestError::Cancelled.is_normal_end());
        assert!(!IngestError::Cancelled.demotes_source());
    }

    #[test]
    fn health_ewma_and_failures() {
        let mut h = SourceHealth::new();
        assert!(h.ewma_ok_bytes.is_nan(), "未采样必须是 NaN，不能当成 0");
        assert!(!h.is_half_dead(), "未采样不算半死");
        h.on_success(100_000);
        assert_eq!(h.ewma_ok_bytes, 100_000.0);
        h.on_success(200_000);
        // 0.3*200000 + 0.7*100000 = 130000
        assert_eq!(h.ewma_ok_bytes, 130_000.0);
        assert_eq!(h.ok_segments, 2);
        assert!(!h.is_half_dead());

        assert!(!h.on_failure(1000));
        assert!(!h.on_failure(2000));
        assert!(h.on_failure(3000), "第三次连续失败应触发降级");
        assert_eq!(h.total_failures, 3);
        // 成功后清零
        h.on_success(50_000);
        assert_eq!(h.consecutive_fail, 0);
    }

    #[test]
    fn half_dead_detection() {
        let mut h = SourceHealth::new();
        h.on_success(1000);
        assert!(h.is_half_dead(), "长期 1KB/片应判半死");
        let mut ok = SourceHealth::new();
        ok.on_success(200_000);
        assert!(!ok.is_half_dead());
    }

    #[test]
    fn cooldown_doubles_and_caps() {
        let mut h = SourceHealth::new();
        h.demote(0);
        assert_eq!(h.cooldown_until_ms, SRC_DEMOTE_COOLDOWN_MS);
        assert_eq!(h.cooldown_steps, 1);
        assert!(h.in_cooldown(SRC_DEMOTE_COOLDOWN_MS - 1));
        assert!(h.is_available(SRC_DEMOTE_COOLDOWN_MS));

        h.demote(0);
        assert_eq!(h.cooldown_until_ms, SRC_DEMOTE_COOLDOWN_MS * 2);
        for _ in 0..10 {
            h.demote(0);
        }
        assert_eq!(
            h.cooldown_until_ms, SRC_DEMOTE_COOLDOWN_MAX_MS,
            "冷却必须封顶 30min，否则一次抖动能凉一整天"
        );
    }

    #[test]
    fn candidates_sorted_stably_by_priority() {
        let m = SourceManager::new(vec![
            cand("c", 2),
            cand("a", 0),
            cand("b", 1),
            cand("a2", 0),
        ]);
        let urls: Vec<&str> = m.candidates().iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls, vec!["a", "a2", "b", "c"], "同优先级必须保留声明顺序");
        assert_eq!(m.current().unwrap().url, "a");
        assert_eq!(m.active_index(), Some(0));
    }

    #[test]
    fn failure_demotes_to_next_and_cools_old() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1), cand("c", 2)]);
        assert!(m.on_failure(10, "demote").is_none());
        assert!(m.on_failure(20, "demote").is_none());
        let ev = m.on_failure(30, "demote").expect("第三次失败应降级");
        assert_eq!(ev.from.as_deref(), Some("hls:a"));
        assert_eq!(ev.to, "hls:b");
        assert_eq!(ev.reason, "demote");
        assert_eq!(ev.at_ms, 30);
        assert_eq!(m.current().unwrap().url, "b");
        // a 进冷却
        assert!(m.candidates()[0].health.in_cooldown(30));
        assert_eq!(m.switches().len(), 1);
    }

    #[test]
    fn locked_source_survives_primary_recovery() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1)]);
        // 把 a 打到降级
        for t in 0..3 {
            m.on_failure(t, "demote");
        }
        assert_eq!(m.current().unwrap().url, "b");
        // b 稳定 3 片 → 锁定
        assert!(!m.on_segment_ok(100_000, 100));
        assert!(!m.on_segment_ok(100_000, 200));
        assert!(m.on_segment_ok(100_000, 300), "第 3 片应完成锁定");
        assert!(m.is_locked());
        // a 冷却到期，但已锁定 → 不切回
        assert!(m
            .try_restore_primary(SRC_DEMOTE_COOLDOWN_MS + 1000)
            .is_none());
        assert_eq!(m.current().unwrap().url, "b");
    }

    #[test]
    fn restore_primary_after_cooldown_when_not_locked() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1)]);
        for t in 0..3 {
            m.on_failure(t, "demote");
        }
        assert_eq!(m.current().unwrap().url, "b");
        // 未锁定 + a 冷却到期 → 试回主源
        let ev = m
            .try_restore_primary(SRC_DEMOTE_COOLDOWN_MS + 10)
            .expect("冷却到期应能试回主源");
        assert_eq!(ev.reason, "restore_primary");
        assert_eq!(ev.to, "hls:a");
        assert_eq!(m.current().unwrap().url, "a");
    }

    #[test]
    fn demote_skips_cooling_sources() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1), cand("c", 2)]);
        // a → 降级到 b，a 冷却
        for t in 0..3 {
            m.on_failure(t, "demote");
        }
        assert_eq!(m.current().unwrap().url, "b");
        // b 也降级：应跳到 c（a 仍在冷却）
        for t in 10..13 {
            m.on_failure(t, "demote");
        }
        assert_eq!(m.current().unwrap().url, "c");
    }

    #[test]
    fn single_source_never_switches() {
        let mut m = SourceManager::new(vec![cand("a", 0)]);
        let mut last = None;
        for t in 0..3 {
            last = m.on_failure(t, "demote");
        }
        assert!(last.is_none(), "单源房间不切换，交由上层状态退避");
        assert_eq!(m.current().unwrap().url, "a");
        assert!(m.candidates()[0].health.in_cooldown(3));
    }

    #[test]
    fn race_set_is_bounded_and_starts_with_current() {
        let m = SourceManager::new(vec![cand("a", 0), cand("b", 1), cand("c", 2)]);
        // 未开竞速 → 只有当前源
        assert_eq!(m.race_set().len(), 1);
        assert_eq!(m.race_set()[0].url, "a");
        let m2 =
            SourceManager::new(vec![cand("a", 0), cand("b", 1), cand("c", 2)]).with_race_width(2);
        let set: Vec<&str> = m2.race_set().iter().map(|s| s.url.as_str()).collect();
        assert_eq!(set, vec!["a", "b"]);
        assert_eq!(m2.race_width(), 2);
    }

    #[test]
    fn all_cooling_detection() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1)]);
        assert!(!m.all_cooling(0));
        for t in 0..3 {
            m.on_failure(t, "demote");
        }
        for t in 10..13 {
            m.on_failure(t, "demote");
        }
        assert!(m.all_cooling(20), "两源都在冷却 → 上层必须退避不能空转");
    }

    #[test]
    fn unlock_allows_restore_in_new_session() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1)]);
        for t in 0..3 {
            m.on_failure(t, "demote");
        }
        // 冷却自降级时刻（t=2）起算，探针时间必须晚于 cooldown_until
        let after = SRC_DEMOTE_COOLDOWN_MS + 100;
        m.lock();
        assert!(m.try_restore_primary(after).is_none());
        m.unlock();
        assert!(m.try_restore_primary(after).is_some());
    }

    #[test]
    fn flv_head_verification() {
        let mut ok = b"FLV".to_vec();
        ok.push(1);
        ok.push(0x05);
        ok.extend_from_slice(&9u32.to_be_bytes());
        ok.extend_from_slice(&[0u8; 4]);
        let h = verify_flv_head(&ok).expect("合法 FLV 头");
        assert_eq!(h.version, 1);
        assert!(h.has_audio() && h.has_video());

        assert!(verify_flv_head(b"short").is_err());
        assert!(verify_flv_head(b"HTTP/1.1 403 Forbidden").is_err());
        assert!(verify_flv_head(b"<html><body>error").is_err());
    }

    #[test]
    fn half_dead_source_triggers_manual_demote() {
        let mut m = SourceManager::new(vec![cand("a", 0), cand("b", 1)]);
        m.on_segment_ok(500, 0);
        m.on_segment_ok(500, 1);
        m.on_segment_ok(500, 2);
        assert!(m.current_half_dead());
        let ev = m.demote(100, "half_dead").expect("半死源应可降级");
        assert_eq!(ev.reason, "half_dead");
        assert_eq!(m.current().unwrap().url, "b");
        assert!(!m.is_locked(), "换源后锁定前提不成立，必须清锁定");
    }
}
