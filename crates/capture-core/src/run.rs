//! run / part 切分（`docs/3-专题/18-分片落盘与转移.md` §3）。
//!
//! # 两种「切」必须分开
//!
//! 录制里有两种完全不同的切分，混成一个 `rollover` 布尔值是本项目踩过的坑：
//!
//! | 动因 | 标志 | 语义 | 收尾后 |
//! |---|---|---|---|
//! | 阈值切分（写满了） | [`SplitReason::Threshold`] | 这个文件到了 `max_duration` / `max_size_mb`，流本身还是连续的 | part 封口留 staging，等合并；**run 未结束** |
//! | 流不连续（真换轨/换编码） | [`SplitReason::Discontinuity`] | 编码/画幅真变了（BIGO 编码变化 / Agora 换轨）；HLS 清单的 `EXT-X-DISCONTINUITY` 只是时间戳重置，不在此列（继续同 part） | 也是新 part，但**必须切断合并组** |
//! | 断流/停止 | [`SplitReason::Interrupted`] | run 真正结束 | 触发合并清理 |
//!
//! 前两种都要开新 part，但**只有第二种必须强制分组**：阈值切分的两个 part 时间轴是
//! 连续的，合并起来天衣无缝；discontinuity 的两个 part 时间轴有跳变，直拼会「边播边停」。
//! 把它们当同一件事处理，就是合并产物时长校验失败的常见来源。
//!
//! # run 与 part 的编号
//!
//! - `run_id` = run 里**第一个 part 的 session id**，后续 part 沿用（不是自己新生成，
//!   否则重启后无法把同一个 run 的 part 认回来）。
//! - `part_no` 从 0 起递增，**只在同一 run 内有效**。

use std::path::{Path, PathBuf};

use vigilrec_media_ffmpeg::probe::{self, MediaProbe, ProbeError};
use vigilrec_state::layout::{session_stem, Layout};

// 切分动因已上移到中立契约 crate：L2 产生、L3/L4 消费，不能定义在某一层内部。
// 这里 re-export 保持 `vigilrec_capture::SplitReason` 路径不变。
pub use vigilrec_contract::SplitReason;

/// 切分阈值。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitLimits {
    /// 单 part 最长时长（秒，0=不限）。
    pub max_duration_sec: f64,
    /// 单 part 最大体积（字节，0=不限）。
    pub max_size_bytes: u64,
}

/// 1 MB 的字节数（配置里 `max_size_mb` 是整数 MB；唯一实现在 `config::units`）。
pub use vigilrec_config::units::MB;

impl Default for SplitLimits {
    fn default() -> Self {
        Self {
            max_duration_sec: 1800.0,
            max_size_bytes: 500 * MB,
        }
    }
}

impl SplitLimits {
    /// 由配置构造（`max_duration` 秒 / `max_size_mb` MB，均 0=不限）。
    pub fn from_config(max_duration_sec: i64, max_size_mb: i64) -> Self {
        Self {
            max_duration_sec: if max_duration_sec > 0 {
                max_duration_sec as f64
            } else {
                0.0
            },
            max_size_bytes: vigilrec_config::units::mb_to_bytes_i64(max_size_mb),
        }
    }

    /// 是否达到任一阈值。
    pub fn exceeded(&self, duration_sec: f64, size_bytes: u64) -> bool {
        let by_time = self.max_duration_sec > 0.0 && duration_sec >= self.max_duration_sec;
        let by_size = self.max_size_bytes > 0 && size_bytes >= self.max_size_bytes;
        by_time || by_size
    }

    /// 是否两个阈值都没设（永不切分）。
    pub fn unlimited(&self) -> bool {
        self.max_duration_sec <= 0.0 && self.max_size_bytes == 0
    }
}

/// 一次录制 run 的进度（part 计数 + 当前 part 的累计）。
#[derive(Debug, Clone, PartialEq)]
pub struct RunTracker {
    run_id: u64,
    part_no: u32,
    started_ms: i64,
    part_duration_sec: f64,
    part_bytes: u64,
    limits: SplitLimits,
    /// 已封口的 part 数（含被切掉的）。
    sealed_parts: u32,
    /// 最近一次有效分片的「秒/字节」速率，用于零时长分片兜底估算。
    secs_per_byte: f64,
}

impl RunTracker {
    /// 新 run（`session_id` 会成为 `run_id`）。
    pub fn new(run_id: u64, started_ms: i64, limits: SplitLimits) -> Self {
        Self {
            run_id,
            part_no: 0,
            started_ms,
            part_duration_sec: 0.0,
            part_bytes: 0,
            limits,
            sealed_parts: 0,
            secs_per_byte: 0.0,
        }
    }

    /// run id。
    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    /// 当前 part 序号。
    pub fn part_no(&self) -> u32 {
        self.part_no
    }

    /// 当前 part 已录时长。
    pub fn part_duration_sec(&self) -> f64 {
        self.part_duration_sec
    }

    /// 当前 part 已写字节。
    pub fn part_bytes(&self) -> u64 {
        self.part_bytes
    }

    /// 已封口 part 数。
    pub fn sealed_parts(&self) -> u32 {
        self.sealed_parts
    }

    /// 累计该片（HLS 一片 / FLV 一 tag 段 / Direct 一块）。
    ///
    /// `duration_sec` 优先取解析出的内容时长（EXTINF 等），对齐 girlscam
    /// `base_secs += duration` 的无条件累加。但直播清单偶有 `EXTINF` 缺失/探测为
    /// 0 的分片，若直接跳过多半会让本 part 时长被低估、该切不切，切分点漂移。
    /// 故当传入时长非正时，**用本片字节数估算一个兜底时长**（按最近一次有效
    /// 分片的「字节→秒」速率折算），保证有内容的 part 不会因为个别零时长分片
    /// 而少算。完全没有历史速率（首片即零时长）时按 0 处理，不影响空 part 判定。
    pub fn add_fragment(&mut self, duration_sec: f64, bytes: u64) {
        if duration_sec.is_finite() && duration_sec > 0.0 {
            self.part_duration_sec += duration_sec;
            // 记录有效速率（秒/字节），供零时长分片兜底估算。
            if bytes > 0 {
                self.secs_per_byte = duration_sec / bytes as f64;
            }
        } else if bytes > 0 && self.secs_per_byte > 0.0 {
            // 零/负时长但有内容：按历史速率折算，避免低估本 part 时长。
            self.part_duration_sec += bytes as f64 * self.secs_per_byte;
        }
        self.part_bytes = self.part_bytes.saturating_add(bytes);
    }

    /// 只累计字节、不累计时长。
    ///
    /// 墙钟口径的调用方（RTMP）在零间隔块上必须用它：`add_fragment(0.0, n)`
    /// 会走「按历史速率兜底折算时长」分支，把同一段墙钟重复计成内容时长，
    /// 导致切分点提前（实测 20s 阈值在 14s 墙钟就触发）。
    pub fn add_bytes(&mut self, bytes: u64) {
        self.part_bytes = self.part_bytes.saturating_add(bytes);
    }

    /// 是否该切（阈值）。
    pub fn should_split(&self) -> bool {
        self.limits
            .exceeded(self.part_duration_sec, self.part_bytes)
    }

    /// 封口当前 part 并推进序号，返回**新 part** 的起始时间戳。
    ///
    /// `now_ms` 用作新 part 的 `started_ms`（part 目录/文件名时间戳按它算）。
    pub fn seal(&mut self, now_ms: i64) -> u32 {
        self.sealed_parts = self.sealed_parts.saturating_add(1);
        self.part_no = self.part_no.saturating_add(1);
        self.part_duration_sec = 0.0;
        self.part_bytes = 0;
        self.started_ms = now_ms;
        self.part_no
    }

    /// 当前 part 的起始时间戳。
    pub fn started_ms(&self) -> i64 {
        self.started_ms
    }

    /// 是否处在「有内容」状态（用来判空 part）。
    pub fn has_content(&self) -> bool {
        self.part_bytes > 0
    }
}

/// 一个已封口 part 的落盘信息（合并器的输入）。
#[derive(Debug, Clone, PartialEq)]
pub struct PartFile {
    /// part 序号（同一 run 内）。
    pub part_no: u32,
    /// 媒体文件路径。
    pub media: PathBuf,
    /// 索引文件路径。
    pub index: PathBuf,
    /// 会话 id。
    pub session_id: u64,
    /// 会话开始时间戳（毫秒）。
    pub started_ms: i64,
    /// 该 part 的时长（秒，来自 `.idx` 累计或 ffprobe）。
    pub duration_sec: f64,
    /// 该 part 的字节数。
    pub bytes: u64,
    /// 该 part 真实墙钟结束时刻（毫秒，来自会话台账 `ended_at`）。
    ///
    /// 对齐 girlscam `group_parts`：它用数据库 `session.ended_ms`（收尾时写入）
    /// 算 gap，而不是用 `started + duration` 现推。`duration_sec` 走 ffprobe
    /// 可播时长，遇 CDN 绝对时间戳或探测失败回退墙钟时会漂移；真实 `ended_ms`
    /// 不受内容时长统计口径影响，分组 gap 判据更稳。`None` 时回退现算。
    pub ended_ms: Option<i64>,
    /// 是否因流不连续而封口（合并时必须切组）。
    pub rollover: bool,
    /// 是否由「过程抖动续录」开出（`split_reason = jitter`）。
    ///
    /// 抖动续录允许比常规阈值更长的墙钟缺口（CDN 恢复时间），合并分组时用
    /// [`JITTER_GAP_TOLERANCE_SEC`] 放宽 gap 判据；但它**不切断合并组**。
    pub jitter: bool,
    /// 清单声明分片总数（实到 + 缺口，来自会话台账 `segment_count + missing_seqs`）。
    ///
    /// `0` = 无台账 / 未知：合并前的缺片守卫据此跳过，不把「不知道」当成「没缺片」。
    pub declared_frags: u64,
    /// 清单缺口分片数（会话台账 `missing_seqs`：滑窗滑出的 + 重试耗尽记账的）。
    pub missing_frags: u64,
    /// 该 part 首片在**清单时间轴**上的累计位置（毫秒，来自 `.idx` 首行
    /// [`vigilrec_media::writer::FragmentMeta::timeline_start_ms`]）。
    ///
    /// `None` = 无清单协议（FLV/RTMP/Agora）或旧台账没写该字段。合并侧优先用它
    /// 算 `preserved` 偏移（`docs/02` §4.3 / `docs/03` §4.0）：清单位置不受系统
    /// 时钟回拨影响，比墙钟跨度可靠。
    pub timeline_start_ms: Option<u64>,
}

impl PartFile {
    /// 该 part 的结束时刻（毫秒，墙钟）。
    ///
    /// **优先用真实 `ended_ms`（会话台账 `ended_at`）**，对齐 girlscam
    /// `group_parts` 用 `session.ended_ms` 的口径。取不到时回退
    /// `started_ms + duration_sec`（内容时长推算）。
    pub fn end_ms(&self) -> i64 {
        if let Some(end) = self.ended_ms {
            return end;
        }
        let ms = if self.duration_sec.is_finite() && self.duration_sec > 0.0 {
            (self.duration_sec * 1000.0) as i64
        } else {
            0
        };
        self.started_ms.saturating_add(ms)
    }

    /// 是否与下一个 part 时间轴连续（可进同一合并组）。
    ///
    /// 判据三条，全部满足才连续：
    ///
    /// 1. `self` 不是 rollover（真换轨/换编码封口的 part **自身**时间轴相对
    ///    前一片有跳变，直拼会让播放器「边播边停」；
    ///    注意只判 `self`——rollover 之后跟着的普通 part 与前一片是连续的，
    ///    若连 `next.rollover` 也判不连续，rollover 会把自己后面那一片也
    ///    切成孤立组，产出大量 1 片小组）；
    /// 2. `part_no` 恰好 +1（中间少一个 part 说明有一段没录上）；
    /// 3. **上一个 part 结束到下一个 part 开始的空隙**不超过 `gap_sec`。
    ///
    /// 第 3 条必须用「结束→开始」而不是「开始→开始」：正常连续的 part
    /// 开始时刻间隔恒等于其时长，用开始时刻算的话阈值只能设成比片长还大，
    /// 等于这条判据失效。
    ///
    /// **抖动续录放宽**：`next.jitter = true` 时 gap 上限抬到
    /// [`JITTER_GAP_TOLERANCE_SEC`]，避免 CDN 恢复的几十秒把同一次直播切成
    /// 一堆小文件；仍不跨 `rollover` 拼接。
    pub fn continues_into(&self, next: &Self, gap_sec: f64) -> bool {
        if self.rollover {
            return false;
        }
        if next.part_no != self.part_no.saturating_add(1) {
            return false;
        }
        let gap = (next.started_ms - self.end_ms()) as f64 / 1000.0;
        let gap_limit = if next.jitter {
            gap_sec.max(JITTER_GAP_TOLERANCE_SEC)
        } else {
            gap_sec
        };
        // 轻微负值（时长按 EXTINF 累计、略大于墙钟）容忍 1s；更大负值说明
        // 时钟回拨或 part 乱序，不能拼。
        (-1.0..=gap_limit).contains(&gap)
    }
}

/// 分组模式（`docs/3-专题/18-分片落盘与转移.md` §5.2）。
///
/// 配置口径对齐 girlscam：`archive_merge_mode == "parts"` 时每
/// `archive_merge_parts_per_group` 片一组（见 [`GroupMode::from_archive_config`]）；
/// 否则（`"duration"` 或非法值归一化后的默认值）按累计时长/体积阈值分组。
/// [`GroupMode::from_config`] 保留两参数签名只为兼容既有调用，固定产出
/// `Duration`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroupMode {
    /// 每满 N 片一组（`archive_merge_mode: parts`）。
    Parts(usize),
    /// 按时长/体积，90% 容差。
    Duration {
        /// 目标时长（秒，0=不限）。
        max_duration_sec: f64,
        /// 目标体积（字节，0=不限）。
        max_size_bytes: u64,
    },
}

/// 分组容差（`docs` 明确 10%）。
pub const GROUP_TOLERANCE: f64 = 0.9;

/// 抖动续录 part 允许的最大墙钟缺口（秒）。
///
/// 与 `app` 侧 `JITTER_MAX_GAP_MS`（600s）对齐：CDN 掉几十秒到几分钟后恢复仍算
/// 同一次直播，允许并进同一组合；超过这个缺口由 run 结束另行处理。
pub const JITTER_GAP_TOLERANCE_SEC: f64 = 600.0;

impl GroupMode {
    /// 由一组阈值构造 `Duration`（兼容既有调用；两个阈值都 `<=0` 时一组到底）。
    pub fn from_config(max_duration_sec: i64, max_size_mb: i64) -> Self {
        Self::Duration {
            max_duration_sec: if max_duration_sec > 0 {
                max_duration_sec as f64
            } else {
                0.0
            },
            max_size_bytes: vigilrec_config::units::mb_to_bytes_i64(max_size_mb),
        }
    }

    /// 由归档配置构造（对齐 girlscam `group_parts`）：
    /// `mode == "parts"` → 每 `parts_per_group` 片一组（片数 `<=0` 归一到 1，
    /// 与 `normalize` 的 `archive_merge_parts_per_group` 兜底一致）；其余值 →
    /// 由时长/体积阈值驱动的 `Duration`。
    pub fn from_archive_config(
        mode: &str,
        parts_per_group: i64,
        max_duration_sec: i64,
        max_size_mb: i64,
    ) -> Self {
        if mode.eq_ignore_ascii_case("parts") {
            Self::Parts(parts_per_group.max(1) as usize)
        } else {
            Self::from_config(max_duration_sec, max_size_mb)
        }
    }

    /// 该组是否已满。
    pub fn is_full(&self, count: usize, duration_sec: f64, bytes: u64) -> bool {
        match self {
            Self::Parts(n) => count >= *n,
            Self::Duration {
                max_duration_sec,
                max_size_bytes,
            } => {
                let by_time =
                    *max_duration_sec > 0.0 && duration_sec >= max_duration_sec * GROUP_TOLERANCE;
                let by_size = *max_size_bytes > 0
                    && bytes >= (*max_size_bytes as f64 * GROUP_TOLERANCE) as u64;
                by_time || by_size
            }
        }
    }
}

/// 分组结果：每组是 part 的下标区间（左闭右开）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// 起始下标（含）。
    pub start: usize,
    /// 结束下标（不含）。
    pub end: usize,
}

impl Group {
    /// 组内片数。
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// 是否空组（正常不会出现）。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 按模式把 part 序列分组。
///
/// `sealed_only=true` 时**最后一组不满也保留**（滚动合并：末尾未满组留待后续，
/// 不产出半成品）；`false` 时把剩余全部并成最后一组（run 结束合并）。
pub fn group_parts(
    parts: &[PartFile],
    mode: GroupMode,
    gap_sec: f64,
    sealed_only: bool,
) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    let mut duration = 0.0f64;
    let mut bytes = 0u64;

    for i in 0..parts.len() {
        // 与前一片不连续 → 立刻切组（把 [start,i) 收掉）
        if i > start && !parts[i - 1].continues_into(&parts[i], gap_sec) {
            groups.push(Group { start, end: i });
            start = i;
            duration = 0.0;
            bytes = 0;
        }
        duration += parts[i].duration_sec.max(0.0);
        bytes = bytes.saturating_add(parts[i].bytes);
        let count = i + 1 - start;
        if mode.is_full(count, duration, bytes) {
            groups.push(Group { start, end: i + 1 });
            start = i + 1;
            duration = 0.0;
            bytes = 0;
        }
    }

    // 末尾剩余：run 结束合并时全并一组；滚动合并且已有满组时留待后续
    if start < parts.len() && (!sealed_only || groups.is_empty()) {
        groups.push(Group {
            start,
            end: parts.len(),
        });
    }
    groups
}

/// 收集一个 run 内所有 part 文件（按 `part_no` 升序）。
///
/// `parts` 由调用方按会话记录给入；本函数只做排序与去重，不扫目录
/// （扫目录会把别的 run 的 part 混进来）。
pub fn collect_parts(mut parts: Vec<PartFile>) -> Vec<PartFile> {
    parts.sort_by_key(|p| (p.part_no, p.started_ms));
    parts.dedup_by_key(|p| p.part_no);
    parts
}

/// 按 part 序号构造 staging 路径（走 `vigilrec_state::layout`，不自己 join）。
///
/// 容器后缀用全局配置的 `output.container`。**只有当这个 run 的每一段都是同一
/// 种容器时才对**；HLS 源的 TS 分片要走 [`part_paths_as`] 显式传真实容器。
pub fn part_paths(
    layout: &Layout,
    platform: &str,
    host: &str,
    started_ms: i64,
    part: Option<u32>,
) -> (PathBuf, PathBuf) {
    part_paths_as(layout, platform, host, started_ms, part, layout.container())
}

/// 同上，但显式指定容器（`mp4` / `ts` / `flv`）。
///
/// 切段场景下各段容器一致，用哪个容器由收流协议决定而不是 `output.container`：
/// TS 分片原样追加的文件名必须是 `.ts`，否则播放器按 `.mp4` 选解复用器打不开。
pub fn part_paths_as(
    layout: &Layout,
    platform: &str,
    host: &str,
    started_ms: i64,
    part: Option<u32>,
    container: &str,
) -> (PathBuf, PathBuf) {
    let dir = layout.session_dir(platform, host, started_ms);
    let stem = session_stem(host, started_ms, part);
    let ext = vigilrec_state::normalize_container(container);
    let media = dir.join(format!("{stem}.{ext}"));
    let index = vigilrec_state::layout::index_path(&media);
    (media, index)
}

/// 探测每个 part 的真实时长（ffprobe 优先，失败回退会话记录）。
///
/// 返回 `(探测成功数, 回退数)`，调用方据此决定是否告警。
pub fn probe_part_durations(
    ffprobe: &str,
    parts: &mut [PartFile],
    fallback_used: &mut usize,
) -> usize {
    let mut ok = 0usize;
    for p in parts.iter_mut() {
        match probe::probe(ffprobe, &p.media) {
            Ok(probe) => match probe.playable_duration() {
                Some(d) => {
                    p.duration_sec = d;
                    ok += 1;
                }
                None => *fallback_used += 1,
            },
            Err(_) => *fallback_used += 1,
        }
    }
    ok
}

/// 期望总时长（各 part 之和）。
pub fn expected_total_secs(parts: &[PartFile]) -> f64 {
    parts.iter().map(|p| p.duration_sec.max(0.0)).sum()
}

/// 合并前的一致性检查：同一组内分辨率/编码必须一致。
///
/// 不一致说明源换过档（自适应码率切换），直拼会产生「画面忽大忽小」，
/// 必须切组而不是硬拼。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatSignature {
    /// 视频编码名。
    pub vcodec: Option<String>,
    /// 宽。
    pub width: Option<u32>,
    /// 高。
    pub height: Option<u32>,
    /// 帧率（取整到 fps 便于比较，避免 29.97/30.0 被判不同）。
    pub fps: Option<u32>,
}

impl FormatSignature {
    /// 由探测结果构造。
    pub fn from_probe(p: &MediaProbe) -> Self {
        let v = p.video();
        Self {
            vcodec: v.and_then(|s| s.codec_name.clone()),
            width: v.and_then(|s| s.width),
            height: v.and_then(|s| s.height),
            fps: v
                .and_then(|s| s.frame_rate())
                .map(|f| f.round().clamp(0.0, 1000.0) as u32),
        }
    }

    /// 是否与另一个签名「足够相同」（可直拼）。
    ///
    /// 判据按文档：vcodec 相同、宽高相同、帧率差 < 3。
    pub fn compatible(&self, other: &Self) -> bool {
        if self.vcodec != other.vcodec || self.width != other.width || self.height != other.height {
            return false;
        }
        self.fps_close(other)
    }

    /// 帧率是否足够接近（差 <3）。
    pub fn fps_close(&self, other: &Self) -> bool {
        match (self.fps, other.fps) {
            (Some(a), Some(b)) => a.abs_diff(b) < 3,
            _ => true,
        }
    }
}

/// 探测签名（失败返回 `None`，调用方按「不比较」处理）。
pub fn probe_signature(ffprobe: &str, path: &Path) -> Result<FormatSignature, ProbeError> {
    let p = probe::probe(ffprobe, path)?;
    Ok(FormatSignature::from_probe(&p))
}

/// 续录 part 的落盘路径：基名换成**本片自己的开始时间**，再追加 `-P{part_no+1:02}`。
///
/// `part_no` 与会话台账一致（0 起），文件名后缀 1 起：part0 为 `-P01`，下一片
/// `-P02`。基准名先从 `current` 剥掉已有的 `-Pnn`，避免叠成 `...-P01-P02`。
/// 实现在 [`vigilrec_state::layout::next_part_media_path`]（落盘命名归 L3）。
#[must_use]
pub fn next_part_media_path(current: &Path, started_ms: i64, part_no: u32) -> PathBuf {
    vigilrec_state::layout::next_part_media_path(current, started_ms, part_no)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn part(no: u32, started_ms: i64, dur: f64, bytes: u64) -> PartFile {
        PartFile {
            part_no: no,
            media: PathBuf::from(format!("/m/p{no}.mp4")),
            index: PathBuf::from(format!("/m/p{no}.idx")),
            session_id: 100 + u64::from(no),
            started_ms,
            duration_sec: dur,
            bytes,
            // 测试里默认不提供真实 ended，让 `end_ms` 走 started+duration 现算。
            ended_ms: None,
            rollover: false,
            jitter: false,
            declared_frags: 0,
            missing_frags: 0,
            timeline_start_ms: None,
        }
    }

    #[test]
    fn limits_from_config_zero_means_unlimited() {
        let l = SplitLimits::from_config(0, 0);
        assert!(l.unlimited());
        assert!(!l.exceeded(1e9, u64::MAX));
    }

    #[test]
    fn limits_exceed_by_time_or_size() {
        let l = SplitLimits::from_config(1800, 500);
        assert!(!l.exceeded(1799.0, 1));
        assert!(l.exceeded(1800.0, 1));
        assert!(l.exceeded(1.0, 500 * MB));
        assert!(!l.exceeded(1.0, 500 * MB - 1));
    }

    #[test]
    fn next_part_path_advances_suffix_and_restamps_time() {
        let p = next_part_media_path(
            Path::new("/s/host_20260101_120000-P01.flv"),
            1_767_240_000_000,
            1,
        );
        assert!(p.to_string_lossy().ends_with("-P02.flv"), "{p:?}");
        assert!(
            !p.to_string_lossy().contains("-P01-"),
            "不得叠成双后缀: {p:?}"
        );
        assert_ne!(p, Path::new("/s/host_20260101_120000-P01.flv"));
    }

    #[test]
    fn next_part_path_without_timestamp_template() {
        let p = next_part_media_path(Path::new("/s/host-P01.flv"), 1_767_240_000_000, 1);
        assert_eq!(p, Path::new("/s/host-P02.flv"));
    }

    #[test]
    fn run_tracker_splits_on_threshold() {
        let mut t = RunTracker::new(7, 1000, SplitLimits::from_config(10, 0));
        assert_eq!(t.run_id(), 7);
        for _ in 0..9 {
            t.add_fragment(1.0, 1024);
            assert!(!t.should_split());
        }
        t.add_fragment(1.0, 1024);
        assert!(t.should_split());
        assert_eq!(t.part_no(), 0);
        let next = t.seal(5000);
        assert_eq!(next, 1);
        assert_eq!(t.part_duration_sec(), 0.0, "封口必须清零累计");
        assert_eq!(t.part_bytes(), 0);
        assert_eq!(t.started_ms(), 5000, "新 part 用新时间戳");
        assert_eq!(t.sealed_parts(), 1);
        assert_eq!(t.run_id(), 7, "run_id 跨 part 不变");
    }

    #[test]
    fn run_tracker_ignores_bad_durations() {
        let mut t = RunTracker::new(1, 0, SplitLimits::default());
        // 无历史速率时，零/负/NaN 时长不加时（避免凭空造时长）。
        t.add_fragment(f64::NAN, 10);
        t.add_fragment(-5.0, 10);
        t.add_fragment(f64::INFINITY, 10);
        assert_eq!(t.part_duration_sec(), 0.0);
        assert_eq!(t.part_bytes(), 30);
    }

    #[test]
    fn add_fragment_zero_duration_falls_back_to_byte_rate() {
        // 先来一段有时长有字节的，建立速率：10s / 1000B = 0.01 s/B。
        let mut t = RunTracker::new(1, 0, SplitLimits::default());
        t.add_fragment(10.0, 1000);
        assert!((t.part_duration_sec() - 10.0).abs() < 1e-9);
        // 再来一片 EXTINF=0 但有 500B：按 0.01 s/B 兜底 → 5s，不会因零时长漏算。
        t.add_fragment(0.0, 500);
        assert!(
            (t.part_duration_sec() - 15.0).abs() < 1e-9,
            "零时长分片应按字节速率兜底累加，实际 {}",
            t.part_duration_sec()
        );
        assert_eq!(t.part_bytes(), 1500);
    }

    #[test]
    fn split_reason_semantics() {
        assert!(SplitReason::Threshold.keeps_run_open());
        assert!(SplitReason::Discontinuity.keeps_run_open());
        assert!(!SplitReason::Interrupted.keeps_run_open());
        assert!(
            !SplitReason::Threshold.breaks_merge_group(),
            "阈值切分时间轴连续，不该切组"
        );
        assert!(SplitReason::Discontinuity.breaks_merge_group());
        assert!(SplitReason::Interrupted.breaks_merge_group());
        assert!(SplitReason::Discontinuity.is_rollover());
        assert!(!SplitReason::Threshold.is_rollover());
    }

    #[test]
    fn end_ms_prefers_real_ended_over_derived() {
        // 真实 ended_ms 优先：即便 duration_sec 因 CDN 绝对时间戳被撑大，
        // gap 判据也用真实墙钟结束。
        let mut a = part(0, 0, 30.0, 100);
        a.ended_ms = Some(10_000);
        assert_eq!(a.end_ms(), 10_000, "有 ended_ms 用真实值");
        // 未提供时回退 started + duration*1000
        let b = part(0, 5_000, 10.0, 100);
        assert_eq!(b.end_ms(), 15_000, "无 ended_ms 回退 started+duration");
        // 用真实 ended_ms 后接缝判连续：a 真实结束 10s，b 从 10s 起 → 连续
        let bn = part(1, 10_000, 10.0, 100);
        assert!(a.continues_into(&bn, 5.0));
    }

    #[test]
    fn parts_continue_only_when_adjacent_and_close() {
        let a = part(0, 0, 10.0, 100);
        let b = part(1, 10_000, 10.0, 100);
        assert!(a.continues_into(&b, 5.0));
        // 间隔过大
        let c = part(1, 60_000, 10.0, 100);
        assert!(!a.continues_into(&c, 5.0));
        // part_no 跳号
        let d = part(2, 10_000, 10.0, 100);
        assert!(!a.continues_into(&d, 5.0));
        // rollover 记在**被不连续打断的那一片**上：它后面的接缝不连续
        let mut e = part(1, 10_000, 10.0, 100);
        e.rollover = true;
        assert!(
            a.continues_into(&e, 5.0),
            "rollover 在 next 上不影响 a→next 的连续性"
        );
        assert!(!e.continues_into(&part(2, 20_000, 10.0, 100), 5.0));
        // 时钟回拨
        let f = part(1, -1000, 10.0, 100);
        assert!(!a.continues_into(&f, 5.0));
    }

    #[test]
    fn group_by_parts_mode() {
        let parts: Vec<_> = (0..7)
            .map(|i| part(i, i as i64 * 10_000, 10.0, 100))
            .collect();
        let g = group_parts(&parts, GroupMode::Parts(3), 60.0, false);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0], Group { start: 0, end: 3 });
        assert_eq!(g[1], Group { start: 3, end: 6 });
        assert_eq!(g[2], Group { start: 6, end: 7 });
    }

    #[test]
    fn sealed_only_keeps_tail_open() {
        let parts: Vec<_> = (0..7)
            .map(|i| part(i, i as i64 * 10_000, 10.0, 100))
            .collect();
        let g = group_parts(&parts, GroupMode::Parts(3), 60.0, true);
        assert_eq!(g.len(), 2, "滚动合并只产出满组");
        assert_eq!(g[1], Group { start: 3, end: 6 });
    }

    #[test]
    fn group_by_duration_uses_ninety_percent() {
        let parts: Vec<_> = (0..6)
            .map(|i| part(i, i as i64 * 100_000, 100.0, 100))
            .collect();
        // 目标 200s，90% = 180s → 两片（200s）满组
        let g = group_parts(
            &parts,
            GroupMode::Duration {
                max_duration_sec: 200.0,
                max_size_bytes: 0,
            },
            60.0,
            false,
        );
        assert_eq!(g.len(), 3);
        assert_eq!(g[0], Group { start: 0, end: 2 });
    }

    #[test]
    fn discontinuity_forces_new_group() {
        let mut parts: Vec<_> = (0..4)
            .map(|i| part(i, i as i64 * 10_000, 10.0, 100))
            .collect();
        // rollover 标在「因不连续而被封口」的 part 上 → 它后面的接缝断
        parts[1].rollover = true;
        let g = group_parts(&parts, GroupMode::Parts(100), 60.0, false);
        assert_eq!(g.len(), 2, "rollover 必须切断");
        assert_eq!(g[0], Group { start: 0, end: 2 });
        assert_eq!(g[1], Group { start: 2, end: 4 });
    }

    #[test]
    fn gap_forces_new_group() {
        let parts = vec![
            part(0, 0, 10.0, 100),
            part(1, 10_000, 10.0, 100),
            part(2, 120_000, 10.0, 100),
        ];
        let g = group_parts(&parts, GroupMode::Parts(100), 5.0, false);
        assert_eq!(g.len(), 2);
        assert_eq!(g[1], Group { start: 2, end: 3 });
    }

    #[test]
    fn single_part_is_one_group() {
        let parts = vec![part(0, 0, 10.0, 100)];
        let g = group_parts(&parts, GroupMode::Parts(3), 5.0, false);
        assert_eq!(g, vec![Group { start: 0, end: 1 }]);
        assert_eq!(g[0].len(), 1);
        assert!(!g[0].is_empty());
    }

    #[test]
    fn empty_parts_yield_no_groups() {
        assert!(group_parts(&[], GroupMode::Parts(3), 5.0, false).is_empty());
        assert!(group_parts(&[], GroupMode::Parts(3), 5.0, true).is_empty());
    }

    #[test]
    fn group_mode_from_config_is_duration_only() {
        assert_eq!(
            GroupMode::from_config(7200, 2048),
            GroupMode::Duration {
                max_duration_sec: 7200.0,
                max_size_bytes: 2048 * MB
            }
        );
        assert_eq!(
            GroupMode::from_config(0, 0),
            GroupMode::Duration {
                max_duration_sec: 0.0,
                max_size_bytes: 0
            },
            "两个阈值都为 0 时一组到底"
        );
        // 一组到底：is_full 恒 false
        let mode = GroupMode::from_config(0, 0);
        assert!(!mode.is_full(9999, 1e9, u64::MAX / 2));
    }

    #[test]
    fn group_mode_from_archive_config_parts_and_duration() {
        // parts 模式：每 N 片一组，N<=0 归一到 1（对齐 girlscam normalize 兜底）
        assert_eq!(
            GroupMode::from_archive_config("parts", 3, 7200, 2048),
            GroupMode::Parts(3)
        );
        assert_eq!(
            GroupMode::from_archive_config("parts", 0, 7200, 2048),
            GroupMode::Parts(1)
        );
        // 大小写不敏感
        assert_eq!(
            GroupMode::from_archive_config("PARTS", 2, 7200, 2048),
            GroupMode::Parts(2)
        );
        // duration 或非法值 → 阈值分组
        assert_eq!(
            GroupMode::from_archive_config("duration", 3, 7200, 2048),
            GroupMode::Duration {
                max_duration_sec: 7200.0,
                max_size_bytes: 2048 * MB
            }
        );
        assert_eq!(
            GroupMode::from_archive_config("", 3, 60, 0),
            GroupMode::Duration {
                max_duration_sec: 60.0,
                max_size_bytes: 0
            }
        );
    }

    #[test]
    fn collect_sorts_and_dedupes() {
        let parts = vec![
            part(2, 2000, 1.0, 1),
            part(0, 0, 1.0, 1),
            part(1, 1000, 1.0, 1),
            part(1, 9999, 2.0, 2),
        ];
        let out = collect_parts(parts);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out.iter().map(|p| p.part_no).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn expected_total_sums_positive() {
        let parts = vec![part(0, 0, 10.5, 1), part(1, 1000, -3.0, 1)];
        assert!((expected_total_secs(&parts) - 10.5).abs() < 1e-9);
    }

    #[test]
    fn signature_compatibility() {
        let a = FormatSignature {
            vcodec: Some("h264".into()),
            width: Some(1920),
            height: Some(1080),
            fps: Some(30),
        };
        let same = FormatSignature {
            fps: Some(31),
            ..a.clone()
        };
        assert!(a.compatible(&same), "帧率差 <3 视为同档");
        let other_fps = FormatSignature {
            fps: Some(25),
            ..a.clone()
        };
        assert!(!a.compatible(&other_fps));
        let other_res = FormatSignature {
            height: Some(720),
            ..a.clone()
        };
        assert!(!a.compatible(&other_res));
        let unknown_fps = FormatSignature {
            fps: None,
            ..a.clone()
        };
        assert!(a.compatible(&unknown_fps), "缺帧率时不比较");
    }

    #[test]
    fn part_paths_use_layout() {
        let layout = Layout::new(
            &vigilrec_config::OutputConfig::default(),
            "{platform}/{host}/{date}/{host}_{date}_{time}.mp4",
            "./data",
        );
        let (media, idx) = part_paths(&layout, "stripchat", "alice", 1_700_000_000_000, Some(3));
        let m = media.to_string_lossy();
        assert!(m.contains("alice_"), "{m}");
        assert!(m.ends_with("-P03.mp4"), "{m}");
        assert_eq!(idx.extension().unwrap(), "idx");
        assert_eq!(idx.parent(), media.parent());
    }

    #[test]
    fn part_paths_single_mode() {
        let layout = Layout::new(
            &vigilrec_config::OutputConfig::default(),
            "{platform}/{host}/{date}/{host}_{date}_{time}.mp4",
            "./data",
        );
        let (media, _) = part_paths(&layout, "douyin", "bob", 1_700_000_000_000, None);
        let m = media.to_string_lossy();
        assert!(!m.contains("-P"), "单片模式不带 part 后缀: {m}");
    }

    #[test]
    fn part_paths_follow_explicit_container() {
        let layout = Layout::new(
            &vigilrec_config::OutputConfig::default(),
            "{platform}/{host}/{date}/{host}_{date}_{time}.mp4",
            "./data",
        );
        // 全局配置说 mp4，但这个 run 的字节是 TS——后缀必须跟真实字节走
        let (media, idx) = part_paths_as(
            &layout,
            "stripchat",
            "alice",
            1_700_000_000_000,
            Some(1),
            "ts",
        );
        assert_eq!(media.extension().unwrap(), "ts");
        assert_eq!(idx.extension().unwrap(), "idx");
        // 未知容器一律回落 mp4，不会写出 `.bin` 这种播放器认不出的后缀
        let (odd, _) = part_paths_as(&layout, "p", "h", 1, None, "weird");
        assert_eq!(odd.extension().unwrap(), "mp4");
    }
}
