//! 运行态快照（两条观测面的唯一数据源）。
//!
//! # 为什么是「快照」而不是「采集器」
//!
//! `21§2.3` 明确「不做常驻后台采集线程：抓取时实时读运行态快照」。这样做的
//! 好处是所有指标都在**同一时刻**取到：若各 gauge 由后台线程分别更新，Grafana
//! 上会看到「房间数 5、但各房间状态加起来 7」这种自相矛盾的画面，排查时反而
//! 增加噪音。
//!
//! # 标签基数
//!
//! `room` 标签用房间 id 的**前 N 位**（[`DEFAULT_ROOM_LABEL_LEN`]，可配
//! `observe.room_label_len`）：房间 id 是用户起的名字，长度不可控；20 路 × 9 平台
//! 的笛卡尔积已经把时间序列推到百级，再让房间 id 长度自由增长会让单次抓取的
//! 响应体涨到几百 KB。截断会带来重名风险，[`room_label`] 用 `-N` 后缀去重。

use serde::Serialize;

use crate::room_state::RoomState;

/// `room` 标签默认取房间 id 的前 N 个字符（`21§6`）。
pub const DEFAULT_ROOM_LABEL_LEN: usize = 8;
/// 允许的上限：再长就失去「控基数」的意义。
pub const MAX_ROOM_LABEL_LEN: usize = 32;

/// 单个房间的采样。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoomSample {
    /// 房间 id（完整，用于 `room_label` 截断）。
    pub room_id: String,
    /// 平台 id（`baoyu`/`douyin`/…）。
    pub platform: String,
    /// 状态。
    pub state: RoomState,
    /// 是否在播。
    pub live: bool,
    /// 会话累计写入字节。
    pub bytes: u64,
    /// 会话累计时长（秒）。
    pub duration_secs: f64,
    /// 会话累计分片数。
    pub segments: u64,
    /// 会话累计缺口分片数（永久失败 + 窗口滑过）。
    pub gaps: u64,
    /// 取流协议（`hls`/`flv`/`direct`/`webrtc`，未知为空串）。
    pub protocol: String,
}

impl RoomSample {
    /// 新建（协议留空）。
    pub fn new(
        room_id: impl Into<String>,
        platform: impl Into<String>,
        state: RoomState,
        live: bool,
    ) -> Self {
        Self {
            room_id: room_id.into(),
            platform: platform.into(),
            state,
            live,
            bytes: 0,
            duration_secs: 0.0,
            segments: 0,
            gaps: 0,
            protocol: String::new(),
        }
    }

    /// 补计数。
    pub fn with_counters(
        mut self,
        bytes: u64,
        duration_secs: f64,
        segments: u64,
        gaps: u64,
    ) -> Self {
        self.bytes = bytes;
        self.duration_secs = duration_secs;
        self.segments = segments;
        self.gaps = gaps;
        self
    }

    /// 补协议。
    pub fn with_protocol(mut self, protocol: impl Into<String>) -> Self {
        self.protocol = protocol.into();
        self
    }

    /// 是否正在录制。
    pub fn is_recording(&self) -> bool {
        self.state == RoomState::Recording
    }
}

/// 一个挂载点的磁盘采样。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskSample {
    /// 用途标签（`staging`/`archive`/…）。
    pub role: String,
    /// 实际路径（进 label，故必须稳定）。
    pub path: String,
    /// 总字节。
    pub total: u64,
    /// 可用字节。
    pub free: u64,
    /// 是否已低于告警水位。
    pub low: bool,
}

impl DiskSample {
    /// 新建。
    pub fn new(role: impl Into<String>, path: impl Into<String>, total: u64, free: u64) -> Self {
        Self {
            role: role.into(),
            path: path.into(),
            total,
            free,
            low: false,
        }
    }

    /// 使用率 0..=1（总量为 0 时返 0 而不是 NaN——NaN 会让 Prometheus 抓取整批失败）。
    pub fn used_ratio(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let used = self.total.saturating_sub(self.free);
        (used as f64 / self.total as f64).clamp(0.0, 1.0)
    }

    /// 使用百分比（整数，给 `/api/system` 用）。
    pub fn used_pct(&self) -> u8 {
        (self.used_ratio() * 100.0).round().clamp(0.0, 100.0) as u8
    }

    /// 标记为低水位。
    pub fn with_low(mut self, low: bool) -> Self {
        self.low = low;
        self
    }
}

/// `vigilrec_network_retry_total{kind}` 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetryCount {
    /// 错误类别（`timeout`/`forbidden`/`rate_limit`/`transport`）。
    pub kind: String,
    /// 次数。
    pub count: u64,
}

/// `vigilrec_ffmpeg_fallback_total{reason}` 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FallbackCount {
    /// 触发原因（`no_init`/`unsupported_codec`/`ts_parse`/…）。
    pub reason: String,
    /// 次数。
    pub count: u64,
}

/// `vigilrec_errors_total{room,code}` 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorCount {
    /// 房间 id（完整；渲染时截断）。
    pub room_id: String,
    /// 错误码（`NET_TIMEOUT`/`AUTH_EXPIRED`/…）。
    pub code: String,
    /// 次数。
    pub count: u64,
}

/// `vigilrec_layer_errors_total{layer,code,retryable}` 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayerErrorCount {
    /// 架构层（`l1_sources` / `l2_protocol` / …）。
    pub layer: String,
    /// 稳定错误码。
    pub code: String,
    /// 是否可重试。
    pub retryable: bool,
    /// 次数。
    pub count: u64,
}

/// `vigilrec_notify_sent_total{channel,ok}` 的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotifyCount {
    /// 渠道名（`telegram#chat`/`discord#host`…，不含凭据）。
    pub channel: String,
    /// 成功次数。
    pub ok: u64,
    /// 失败次数。
    pub failed: u64,
}

/// 一次抓取用的完整运行态快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Snapshot {
    /// 版本号（`vigilrec_build_info{version}`）。
    pub version: String,
    /// API 版本（`vigilrec_build_info{api_version}`）。
    pub api_version: String,
    /// 进程运行时长（秒）。
    pub uptime_secs: u64,
    /// 房间采样。
    pub rooms: Vec<RoomSample>,
    /// 磁盘采样。
    pub disks: Vec<DiskSample>,
    /// 活跃会话数按协议聚合（`vigilrec_session_active{protocol}`）。
    pub sessions_by_protocol: Vec<(String, u64)>,
    /// 网络重试。
    pub retries: Vec<RetryCount>,
    /// ffmpeg 兜底。
    pub fallbacks: Vec<FallbackCount>,
    /// 错误码计数。
    pub errors: Vec<ErrorCount>,
    /// 按层聚合的失败计数（`vigilrec_layer_errors_total`）。
    pub layer_errors: Vec<LayerErrorCount>,
    /// 通知发送。
    pub notify: Vec<NotifyCount>,
    /// 探测队列当前深度（gauge）。
    pub probe_queue_depth: u64,
    /// 后处理成功数。
    pub post_completed: u64,
    /// 后处理失败数。
    pub post_failed: u64,
    /// `room` 标签截断长度。
    pub room_label_len: usize,
}

impl Snapshot {
    /// 新建空快照（版本与 API 版本必须显式给）。
    pub fn new(version: impl Into<String>, api_version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            api_version: api_version.into(),
            room_label_len: DEFAULT_ROOM_LABEL_LEN,
            ..Default::default()
        }
    }

    /// 设置房间标签截断长度（钳到 `1..=MAX_ROOM_LABEL_LEN`）。
    pub fn with_room_label_len(mut self, len: usize) -> Self {
        self.room_label_len = len.clamp(1, MAX_ROOM_LABEL_LEN);
        self
    }

    /// 设置运行时长。
    pub fn with_uptime(mut self, secs: u64) -> Self {
        self.uptime_secs = secs;
        self
    }

    /// 推入房间采样。
    pub fn push_room(&mut self, room: RoomSample) {
        self.rooms.push(room);
    }

    /// 推入磁盘采样。
    pub fn push_disk(&mut self, disk: DiskSample) {
        self.disks.push(disk);
    }

    /// 房间总数。
    pub fn rooms_total(&self) -> usize {
        self.rooms.len()
    }

    /// 在播房间数。
    pub fn rooms_live(&self) -> usize {
        self.rooms.iter().filter(|r| r.live).count()
    }

    /// 正在录制房间数。
    pub fn rooms_recording(&self) -> usize {
        self.rooms.iter().filter(|r| r.is_recording()).count()
    }

    /// 处于退避的房间数。
    pub fn rooms_backoff(&self) -> usize {
        self.rooms
            .iter()
            .filter(|r| r.state == RoomState::Backoff)
            .count()
    }

    /// 暂停的房间数（磁盘低水位）。
    pub fn rooms_paused(&self) -> usize {
        self.rooms
            .iter()
            .filter(|r| r.state == RoomState::Paused)
            .count()
    }

    /// 各状态房间数（按编码升序，含 0 项）。
    ///
    /// **含 0 项**：`vigilrec_rooms_total{state="paused"}` 若在没房间暂停时
    /// 整条缺失，Grafana 的 `sum(rooms_total)` 会漏掉该状态，图上表现为曲线
    /// 突然掉一段而不是「一直是 0」。
    pub fn rooms_by_state(&self) -> Vec<(RoomState, usize)> {
        RoomState::all()
            .iter()
            .map(|s| (*s, self.rooms.iter().filter(|r| r.state == *s).count()))
            .collect()
    }

    /// 会话累计字节总和。
    pub fn total_bytes(&self) -> u64 {
        self.rooms.iter().map(|r| r.bytes).sum()
    }

    /// 会话累计时长总和（秒）。
    pub fn total_duration_secs(&self) -> f64 {
        self.rooms.iter().map(|r| r.duration_secs).sum()
    }

    /// 会话累计分片总和。
    pub fn total_segments(&self) -> u64 {
        self.rooms.iter().map(|r| r.segments).sum()
    }

    /// 会话累计缺口总和。
    pub fn total_gaps(&self) -> u64 {
        self.rooms.iter().map(|r| r.gaps).sum()
    }

    /// 任一磁盘低水位。
    pub fn disk_low(&self) -> bool {
        self.disks.iter().any(|d| d.low)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sample() -> Snapshot {
        let mut s = Snapshot::new("0.1.0", "1.0");
        s.push_room(
            RoomSample::new("alice", "stripchat", RoomState::Recording, true)
                .with_counters(1024, 30.0, 10, 0)
                .with_protocol("hls"),
        );
        s.push_room(RoomSample::new("bob", "baoyu", RoomState::Idle, false));
        s.push_room(RoomSample::new("carol", "douyin", RoomState::Backoff, true));
        s.push_room(RoomSample::new("dave", "douyin", RoomState::Paused, false));
        s
    }

    #[test]
    fn aggregates_count_states() {
        let s = sample();
        assert_eq!(s.rooms_total(), 4);
        assert_eq!(s.rooms_live(), 2);
        assert_eq!(s.rooms_recording(), 1);
        assert_eq!(s.rooms_backoff(), 1);
        assert_eq!(s.rooms_paused(), 1);
    }

    /// 每个状态都要出现，哪怕计数为 0。
    #[test]
    fn rooms_by_state_keeps_zero_buckets() {
        let s = sample();
        let m = s.rooms_by_state();
        assert_eq!(m.len(), 8);
        let idle = m.iter().find(|(k, _)| *k == RoomState::Idle).unwrap();
        assert_eq!(idle.1, 1);
        let probing = m.iter().find(|(k, _)| *k == RoomState::Probing).unwrap();
        assert_eq!(probing.1, 0);
    }

    #[test]
    fn counters_sum_across_rooms() {
        let s = sample();
        assert_eq!(s.total_bytes(), 1024);
        assert!((s.total_duration_secs() - 30.0).abs() < f64::EPSILON);
        assert_eq!(s.total_segments(), 10);
        assert_eq!(s.total_gaps(), 0);
    }

    /// 总容量为 0 时必须返 0 而不是 NaN——NaN 会让整批抓取失败。
    #[test]
    fn zero_total_disk_is_not_nan() {
        let d = DiskSample::new("staging", "/m", 0, 0);
        assert_eq!(d.used_ratio(), 0.0);
        assert!(d.used_ratio().is_finite());
        assert_eq!(d.used_pct(), 0);
    }

    #[test]
    fn disk_ratio_is_clamped() {
        // 可用大于总量（挂载点统计抖动时会出现）不能算出负数。
        let d = DiskSample::new("staging", "/m", 100, 200);
        assert_eq!(d.used_ratio(), 0.0);
        let d = DiskSample::new("archive", "/a", 100, 10);
        assert!((d.used_ratio() - 0.9).abs() < 1e-9);
        assert_eq!(d.used_pct(), 90);
    }

    #[test]
    fn disk_low_is_any_mount() {
        let mut s = sample();
        s.push_disk(DiskSample::new("staging", "/s", 100, 50));
        assert!(!s.disk_low());
        s.push_disk(DiskSample::new("archive", "/a", 100, 2).with_low(true));
        assert!(s.disk_low());
    }

    #[test]
    fn room_label_len_is_clamped() {
        assert_eq!(
            Snapshot::new("v", "a")
                .with_room_label_len(0)
                .room_label_len,
            1
        );
        assert_eq!(
            Snapshot::new("v", "a")
                .with_room_label_len(999)
                .room_label_len,
            MAX_ROOM_LABEL_LEN
        );
        assert_eq!(Snapshot::default().room_label_len, 0, "Default 不设长度");
        assert_eq!(
            Snapshot::new("v", "a").room_label_len,
            DEFAULT_ROOM_LABEL_LEN
        );
    }

    #[test]
    fn snapshot_serialises_for_api() {
        let s = sample();
        let j = serde_json::to_string(&s).unwrap();
        assert!(j.contains("\"room_id\":\"alice\""));
        assert!(j.contains("\"state\":\"recording\""));
        assert!(j.contains("\"uptime_secs\":0"));
    }

    #[test]
    fn default_snapshot_is_empty_and_consistent() {
        let s = Snapshot::default();
        assert_eq!(s.rooms_total(), 0);
        assert_eq!(s.rooms_recording(), 0);
        assert!(!s.disk_low());
        assert_eq!(s.rooms_by_state().len(), 8);
    }
}
