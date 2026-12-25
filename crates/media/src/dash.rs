//! MPD（DASH）清单解析 + 分片寻址展开（对齐 21-收流协议规范总表 §7）。
//!
//! # 为什么只做到「展开成分片列表」为止
//!
//! §7 把 DASH 定成**预留**：协议层顺带支持（MPD 解析 → 分片），首版不投产能。
//! 所以本模块的边界就是「把 MPD 变成与 HLS 同一形状的 `(init, segments)` 列表」，
//! 下载、解密、落盘全部复用 HLS 那套引擎（`crates/capture/src/session.rs`）——
//! 多写一个下载器只会多一份 bug，而两条协议的差别真的只在寻址方式上。
//!
//! # 两种寻址
//!
//! - `SegmentTemplate`：URL 由模板 + `$Number$`/`$Time$`/`$Bandwidth$`/
//!   `$RepresentationID$` 展开。**`$Number$` 与 `$Time$` 是两条不同的轴**：
//!   前者按 `startNumber` 递增，后者是 `SegmentTimeline` 里的累计时间；
//!   混用（用 `$Number$` 模板配时间轴）会拼出一批 404。
//! - `SegmentList`：`<SegmentURL media="...">` 逐条列出，配合 `SegmentTimeline`
//!   给出每条的时长。也允许只有列表没有时间轴（此时时长靠 `duration` 均分）。
//!
//! `SegmentBase`（单文件 + `sidx` 索引）**不展开**：它要求解析 MP4 box 拿
//! `sidx` 里的偏移表，属于「按字节范围取一个文件」的另一种模型，与分片下载
//! 引擎的假设不兼容。遇到它返 [`DashError::SegmentBaseUnsupported`]，让上层
//! 明确报「暂不支持」而不是悄悄产出零分片。
//!
//! # 与参考实现的差异
//!
//! 参考实现（`refs/N_m3u8DL-CLI/N_m3u8DL-CLI/MPDParser.cs`）走「先把模板改写成
//! `{{Number}}` 占位符再用正则填充」的路线，能处理 `$Number%05d$` 这类补零格式，
//! 但那段 `PrepareTemplate`/`PadNumber` 的状态机对 `$$`（字面美元符）与
//! 多个占位符出现在同一段的处理相当绕。这里改成**单遍扫描 + 逐段替换**：
//! `$` 成对出现才是占位符，`$$` 直接产出字面 `$`，`$Name%0Nd$` 里的格式串
//! 只认十进制补零（这是 DASH 规范里唯一有定义的格式）。
//!
//! # 时间解析
//!
//! `mediaPresentationDuration` / `@duration` / `@d` 都是 `ISO 8601` 时长
//! （`PT1H2M3.5S`）。不用 `chrono`：它解析的是时间点不是时长，而且本 crate
//! 的依赖已经很重。手写的解析器只认 `P[nD][T[nH][nM][n[.n]S]]`，够 MPD 用。

use std::collections::BTreeMap;

/// 单片 MPD 里可能出现的分片数量上限。
///
/// 24 小时 × 每 2 秒一片 = 43200 片，给 8 倍余量。超了说明 MPD 的
/// `SegmentTimeline` 里某个 `@r` 被写成了天文数字（`r="1000000"` 这种），
/// 展开会在内存里造出几百万条 URL 然后把进程打死——直接报错更安全。
pub const MAX_FRAGMENTS: usize = 350_000;

/// MPD 里一个可下载的分片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashSegment {
    /// 分片绝对 URL。
    pub url: String,
    /// 时长（毫秒）；未知为 0（此时上层按「无 EXTINF」处理）。
    pub duration_ms: u64,
    /// `mediaRange`/`<SegmentURL mediaRange>` 指定的字节范围（`bytes=a-b`）。
    ///
    /// `Some` 表示该「分片」其实是同一个文件的一段，取的时候必须带 `Range`
    /// 头，否则会拿到整个文件。
    pub byte_range: Option<String>,
}

/// 展开后的 DASH 媒体流（一个 Representation）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashStream {
    /// `Representation@id`（可能为空——规范允许省略，此时用 `$Bandwidth$` 区分）。
    pub representation_id: String,
    /// `mimeType`（如 `video/mp4`）。
    pub mime_type: String,
    /// `codecs`（如 `avc1.64001f`）。
    pub codecs: Option<String>,
    /// `bandwidth`（bps）。
    pub bandwidth: u64,
    /// `width`/`height`（音轨为 `None`）。
    pub resolution: Option<(u32, u32)>,
    /// `lang`。
    pub lang: Option<String>,
    /// 初始化段绝对 URL（`<Initialization sourceURL>` 或模板展开结果）。
    pub init: Option<String>,
    /// 初始化段的字节范围。
    pub init_range: Option<String>,
    /// 分片列表（按播放顺序）。
    pub segments: Vec<DashSegment>,
    /// MPD 是否是直播（根节点 `@type="dynamic"`）。
    ///
    /// 静态（`static`）清单展开出的分片就是全集，转出的播放列表带 `ENDLIST`；
    /// 动态清单只能看到当前滚动窗口，必须由上层每轮重拉 MPD 取增量。
    pub dynamic: bool,
}

impl DashStream {
    /// 是否视频轨。
    pub fn is_video(&self) -> bool {
        self.mime_type.starts_with("video/")
    }

    /// 是否音频轨。
    pub fn is_audio(&self) -> bool {
        self.mime_type.starts_with("audio/")
    }

    /// 总时长（毫秒，分片时长求和）。
    pub fn total_duration_ms(&self) -> u64 {
        self.segments.iter().map(|s| s.duration_ms).sum()
    }
}

/// MPD 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashError {
    /// XML 不合法。
    Xml(String),
    /// 根节点不是 `MPD`。
    NotMpd,
    /// 没有任何可下载的 Representation。
    NoStreams,
    /// 用了 `SegmentBase`（单文件 + sidx 索引），本模块不展开。
    SegmentBaseUnsupported,
    /// 模板里出现不认识的占位符。
    BadTemplate(String),
    /// 分片数量超过 [`MAX_FRAGMENTS`]。
    TooManyFragments(usize),
    /// 时长字符串无法解析。
    BadDuration(String),
}

impl std::fmt::Display for DashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Xml(e) => write!(f, "MPD XML 解析失败：{e}"),
            Self::NotMpd => write!(f, "根节点不是 MPD"),
            Self::NoStreams => write!(f, "MPD 里没有可下载的音视频 Representation"),
            Self::SegmentBaseUnsupported => {
                write!(f, "MPD 用 SegmentBase（单文件 + sidx 索引），首版不展开")
            }
            Self::BadTemplate(t) => write!(f, "MPD 模板无法展开：{t}"),
            Self::TooManyFragments(n) => write!(f, "MPD 展开出 {n} 个分片，超过上限"),
            Self::BadDuration(s) => write!(f, "时长字符串无法解析：{s}"),
        }
    }
}

impl std::error::Error for DashError {}

/// 解析 ISO 8601 时长（`PT1H2M3.5S`、`P1DT2H`）成毫秒。
///
/// 只认 `PnDTnHnMnS` 形态：MPD 里出现的时长没有「年/月」（那两种长度不固定，
/// 出现在媒体时长里没有意义），也允许负号（`-PT1S` 表示 period 早于基准，
/// 展开分片时按 0 处理）。
pub fn parse_duration_ms(raw: &str) -> Result<u64, DashError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(DashError::BadDuration(raw.to_string()));
    }
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let body = body
        .strip_prefix('P')
        .or_else(|| body.strip_prefix('p'))
        .ok_or_else(|| DashError::BadDuration(raw.to_string()))?;
    let mut days = 0f64;
    let mut hours = 0f64;
    let mut minutes = 0f64;
    let mut seconds = 0f64;
    let mut num = String::new();
    let mut in_time = false;
    for ch in body.chars() {
        match ch {
            'T' | 't' => {
                in_time = true;
                num.clear();
            }
            '0'..='9' | '.' | ',' => num.push(if ch == ',' { '.' } else { ch }),
            'D' | 'd' => {
                days = parse_num(&num, raw)?;
                num.clear();
            }
            'H' | 'h' if in_time => {
                hours = parse_num(&num, raw)?;
                num.clear();
            }
            'M' | 'm' if in_time => {
                minutes = parse_num(&num, raw)?;
                num.clear();
            }
            'S' | 's' if in_time => {
                seconds = parse_num(&num, raw)?;
                num.clear();
            }
            _ => return Err(DashError::BadDuration(raw.to_string())),
        }
    }
    let total = days * 86_400.0 + hours * 3_600.0 + minutes * 60.0 + seconds;
    if neg || total <= 0.0 {
        return Ok(0);
    }
    Ok((total * 1000.0).round() as u64)
}

fn parse_num(raw: &str, whole: &str) -> Result<f64, DashError> {
    if raw.is_empty() {
        return Err(DashError::BadDuration(whole.to_string()));
    }
    raw.parse::<f64>()
        .map_err(|_| DashError::BadDuration(whole.to_string()))
}

/// 直播 MPD 的已发布窗口（相对 `availabilityStartTime` 的毫秒偏移）。
#[derive(Debug, Clone, Copy)]
struct LiveWindow {
    /// 窗口末端：`publishTime - availabilityStartTime`。
    end_ms: u64,
    /// 回看深度（`timeShiftBufferDepth`）；0 表示清单没写。
    depth_ms: u64,
}

/// 解析 MPD 的时间点（`2024-01-01T00:00:00[.fff]Z`）成 Unix 毫秒。
///
/// 只认 UTC（规范要求 `availabilityStartTime`/`publishTime` 必须带 `Z`）。
/// 用 [`days_from_civil`] 手算，避免为两个属性引入日期库。
fn parse_utc_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix('z'))?;
    let (date, time) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() {
        return None;
    }
    let mut t = time.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_part = t.next()?;
    if t.next().is_some() {
        return None;
    }
    let (sec, frac) = match sec_part.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (sec_part, None),
    };
    let sec: i64 = sec.parse().ok()?;
    let ms = match frac {
        Some(f) if !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()) => {
            let mut digits: String = f.chars().take(3).collect();
            while digits.len() < 3 {
                digits.push('0');
            }
            digits.parse::<i64>().ok()?
        }
        Some(_) => return None,
        None => 0,
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + sec * 1000 + ms)
}

/// 公历日期 → 距 1970-01-01 的天数（Howard Hinnant 算法，支持闰年）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 当前 Unix 毫秒（MPD 没写 `publishTime` 时兜底）。
///
/// 走项目唯一时钟入口，不直接调 `SystemTime::now()`。
fn now_utc_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

/// 展开一个 URL 模板。
///
/// 支持的占位符：`$RepresentationID$`、`$Number$`、`$Time$`、`$Bandwidth$`，
/// 以及带补零格式的 `$Number%05d$` / `$Time%08d$`。`$$` 产出字面 `$`。
///
/// 不认识的占位符返 [`DashError::BadTemplate`]：静默保留原文会让 URL 里带着
/// `$Foo$` 去请求，服务端回 404，日志里看不出根因。
pub fn expand_template(
    template: &str,
    representation_id: &str,
    number: u64,
    time: u64,
    bandwidth: u64,
) -> Result<String, DashError> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut chars = template.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }
        // `$$` → 字面 `$`
        if chars.peek().is_some_and(|(_, c)| *c == '$') {
            chars.next();
            out.push('$');
            continue;
        }
        // 读占位符名到下一个 `$`
        let mut name = String::new();
        let mut closed = false;
        for (_, c) in chars.by_ref() {
            if c == '$' {
                closed = true;
                break;
            }
            name.push(c);
        }
        if !closed {
            return Err(DashError::BadTemplate(format!("占位符未闭合：${name}")));
        }
        out.push_str(&resolve_placeholder(
            &name,
            representation_id,
            number,
            time,
            bandwidth,
        )?);
    }
    Ok(out)
}

/// 解析单个占位符（`name` 是 `$...$` 中间那一段）。
fn resolve_placeholder(
    name: &str,
    representation_id: &str,
    number: u64,
    time: u64,
    bandwidth: u64,
) -> Result<String, DashError> {
    if name == "RepresentationID" {
        return Ok(representation_id.to_string());
    }
    // `Name%0Nd`
    let (key, width) = match name.split_once('%') {
        Some((k, fmt)) => {
            let digits = fmt
                .strip_suffix('d')
                .and_then(|w| w.strip_prefix('0'))
                .filter(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()))
                .ok_or_else(|| DashError::BadTemplate(format!("$%{name}$")))?;
            let width = digits
                .parse::<usize>()
                .map_err(|_| DashError::BadTemplate(format!("$%{name}$")))?;
            // 补零宽度来自清单（用户可控）：`%099999999$` 会让 format! 的填充量
            // 撑到上亿直接 OOM。真实模板最多 10 位，20 已足够宽。
            if width > 20 {
                return Err(DashError::BadTemplate(format!("$%{name}$")));
            }
            (k, Some(width))
        }
        None => (name, None),
    };
    let value = match key {
        "Number" => number,
        "Time" => time,
        "Bandwidth" => bandwidth,
        other => return Err(DashError::BadTemplate(format!("${other}$"))),
    };
    Ok(match width {
        Some(w) => format!("{value:0w$}"),
        None => value.to_string(),
    })
}

/// MPD 里的一条 `<S>`（`SegmentTimeline` 项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimelineEntry {
    /// 起始时间（timescale 单位）；`None` 表示紧接上一条。
    start: Option<u64>,
    /// 单段时长（timescale 单位）。
    duration: u64,
    /// 重复次数（`@r`，表示**额外**重复，所以实际段数是 `r+1`）。
    repeat: u64,
}

/// 展开 `SegmentTimeline` 成 `(起始时间, 时长)` 列表。
///
/// `@r="-1"` 是「重复到 period 结束」的写法：静态清单靠 `period_ms` 收敛，
/// 动态清单（`Period@duration` 通常为 0）靠直播可用窗口 `live_window` 收敛；
/// 两者都没有时由 [`MAX_FRAGMENTS`] 兜底——一旦出现且不设上限就是死循环。
/// 返回 `(起始时间, 时长ms, 序号)`：序号从 0 起按全部段累计（窗口裁掉的前缀也计入），
/// 供 `$Number$` 模板在动态窗口裁剪后仍能算出真实片号。
fn expand_timeline(
    entries: &[TimelineEntry],
    timescale: u64,
    period_ms: u64,
    live_window: Option<LiveWindow>,
    trim_window: bool,
) -> Result<Vec<(u64, u64, u64)>, DashError> {
    let scale = timescale.max(1);
    // 动态清单没有 Period@duration：用「当前发布点 - 可用窗口」推出只保留窗口内的分片，
    // 否则 r="-1" 从 0 展开会造出整段历史（上万片）并撞 MAX_FRAGMENTS 整份解析失败。
    let (window_end_units, window_depth_units) = match live_window.filter(|_| period_ms == 0) {
        Some(w) if trim_window => (
            Some((w.end_ms.saturating_mul(scale) / 1000).max(1)),
            w.depth_ms.saturating_mul(scale) / 1000,
        ),
        _ => (None, 0),
    };
    let mut out: Vec<(u64, u64, u64)> = Vec::new();
    let mut cursor = 0u64;
    let mut ordinal = 0u64;
    for e in entries {
        let start = e.start.unwrap_or(cursor);
        let unbounded = e.repeat == u64::MAX;
        // `@r="-1"`（解析成 u64::MAX）是「重复到 period 结束」：交给 period_ms /
        // 直播窗口的收敛条件停。不能当成 0——那样只展 1 段、后面的分片全丢。
        let repeat = if unbounded {
            MAX_FRAGMENTS as u64
        } else {
            e.repeat
        };
        let effective_depth = if window_depth_units > 0 {
            window_depth_units
        } else {
            e.duration.saturating_mul(3)
        };
        // 只裁无界重复（r="-1"）的历史前缀：显式条目的段数与顺序必须原样保留。
        let window_start = window_end_units
            .filter(|_| unbounded)
            .map(|end| end.saturating_sub(effective_depth));
        let mut t = start;
        // 单条最多试 MAX_FRAGMENTS 次，防 @d=0 时窗口跳过分支死循环。
        for tried in 0..=repeat {
            if tried >= MAX_FRAGMENTS as u64 {
                break;
            }
            let cur_ordinal = ordinal;
            ordinal = ordinal.saturating_add(1);
            if let Some(ws) = window_start {
                if ws > 0 && t.saturating_add(e.duration) <= ws {
                    t = t.saturating_add(e.duration);
                    continue;
                }
            }
            if out.len() >= MAX_FRAGMENTS {
                return Err(DashError::TooManyFragments(out.len()));
            }
            let dur_ms = e.duration.saturating_mul(1000) / scale;
            out.push((t, dur_ms, cur_ordinal));
            t = t.saturating_add(e.duration);
            // period 有明确时长时，越过末尾就停：`r="-1"` 靠这条收敛。
            if period_ms > 0 && t.saturating_mul(1000) / scale >= period_ms {
                break;
            }
            if unbounded && window_end_units.is_some_and(|we| t >= we) {
                break;
            }
        }
        cursor = t;
    }
    Ok(out)
}

/// 解析 MPD 清单。
///
/// `base_url` 是 MPD 自身的绝对 URL，用于把相对路径解析成绝对地址。
/// 返回全部可下载的 Representation（视频与音频各可能多条）。
pub fn parse_mpd(text: &str, base_url: &str) -> Result<Vec<DashStream>, DashError> {
    let doc = roxmltree::Document::parse(text).map_err(|e| DashError::Xml(e.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err(DashError::NotMpd);
    }
    // 命名空间无关：DASH 的 MPD 元素名固定无前缀（`xmlns="urn:mpeg:dash:schema:mpd:2011"`），
    // 而 roxmltree 的 `tag_name().name()` 已剥掉前缀，所以直接按本地名匹配。
    let mpd_duration_ms = root
        .attribute("mediaPresentationDuration")
        .map(parse_duration_ms)
        .transpose()?
        .unwrap_or(0);
    // 直播清单：`@type="dynamic"` 没有总时长，只能按「已发布窗口」推算
    // `$Number$` 的范围。窗口末端 = `publishTime`（缺省用本机时间）相对
    // `availabilityStartTime` 的偏移，起点再往前退 `timeShiftBufferDepth`。
    let dynamic = root
        .attribute("type")
        .is_some_and(|t| t.eq_ignore_ascii_case("dynamic"));
    let live_window = if dynamic {
        let depth_ms = root
            .attribute("timeShiftBufferDepth")
            .map(parse_duration_ms)
            .transpose()?
            .unwrap_or(0);
        root.attribute("availabilityStartTime")
            .and_then(parse_utc_ms)
            .map(|ast| {
                let now = root
                    .attribute("publishTime")
                    .and_then(parse_utc_ms)
                    .unwrap_or_else(now_utc_ms);
                LiveWindow {
                    end_ms: u64::try_from(now.saturating_sub(ast)).unwrap_or(0),
                    depth_ms,
                }
            })
    } else {
        None
    };
    // MPD 级 `<BaseURL>` 改写基准地址（有的 CDN 把真实前缀放在这里）。
    let mpd_base = match child_text(root, "BaseURL") {
        Some(b) => join_url(base_url, b.trim())?,
        None => base_url.to_string(),
    };

    let mut streams = Vec::new();
    for period in root.children().filter(|n| is_elem(*n, "Period")) {
        let period_ms = match period.attribute("duration") {
            Some(d) => parse_duration_ms(d)?,
            None => mpd_duration_ms,
        };
        let period_base = match child_text(period, "BaseURL") {
            Some(b) => join_url(&mpd_base, b.trim())?,
            None => mpd_base.clone(),
        };
        for set in period.children().filter(|n| is_elem(*n, "AdaptationSet")) {
            let set_base = match child_text(set, "BaseURL") {
                Some(b) => join_url(&period_base, b.trim())?,
                None => period_base.clone(),
            };
            // AdaptationSet 级的模板/时间轴是 Representation 的默认值。
            let set_tmpl = segment_template(set)?;
            let set_list = segment_list(set);
            let set_timeline = timeline(set)?;
            let set_mime = set.attribute("mimeType").unwrap_or("").to_string();
            for rep in set.children().filter(|n| is_elem(*n, "Representation")) {
                let mime = rep
                    .attribute("mimeType")
                    .map(str::to_string)
                    .unwrap_or_else(|| set_mime.clone());
                // 字幕/图片轨不要：录制器只处理音视频。
                if !mime.starts_with("video/") && !mime.starts_with("audio/") {
                    continue;
                }
                let rep_id = rep.attribute("id").unwrap_or("").to_string();
                let bandwidth = rep
                    .attribute("bandwidth")
                    .and_then(|b| b.parse::<u64>().ok())
                    .unwrap_or(0);
                let rep_base = match child_text(rep, "BaseURL") {
                    Some(b) => join_url(&set_base, b.trim())?,
                    None => set_base.clone(),
                };
                let tmpl = segment_template(rep)?.or(set_tmpl.clone());
                let list = segment_list(rep).or(set_list.clone());
                let timeline = timeline(rep)?.or(set_timeline.clone());

                // `SegmentBase` 只在没有 Template/List 时才算「真用了它」。
                if tmpl.is_none() && list.is_none() && has_segment_base(rep) {
                    return Err(DashError::SegmentBaseUnsupported);
                }
                let Some((init, init_range, segments)) = build_segments(
                    &rep_base,
                    &rep_id,
                    bandwidth,
                    tmpl,
                    list,
                    timeline,
                    SegmentClock {
                        period_ms,
                        live_window,
                    },
                )?
                else {
                    // 既没模板也没列表：这个 Representation 无法寻址（可能是
                    // 纯 `SegmentBase` 的另一种写法），跳过而不是整份 MPD 失败——
                    // 同一份 MPD 里音轨常有模板、视频轨用 SegmentBase。
                    continue;
                };
                streams.push(DashStream {
                    representation_id: rep_id,
                    mime_type: mime,
                    codecs: rep
                        .attribute("codecs")
                        .map(str::to_string)
                        .or_else(|| set.attribute("codecs").map(str::to_string)),
                    bandwidth,
                    resolution: rep
                        .attribute("width")
                        .and_then(|w| w.parse().ok())
                        .zip(rep.attribute("height").and_then(|h| h.parse().ok()))
                        .or_else(|| {
                            set.attribute("width")
                                .and_then(|w| w.parse().ok())
                                .zip(set.attribute("height").and_then(|h| h.parse().ok()))
                        }),
                    lang: rep
                        .attribute("lang")
                        .map(str::to_string)
                        .or_else(|| set.attribute("lang").map(str::to_string)),
                    init,
                    init_range,
                    segments,
                    dynamic,
                });
            }
        }
    }
    if streams.is_empty() {
        return Err(DashError::NoStreams);
    }
    Ok(streams)
}

fn is_elem(node: roxmltree::Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn child_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|n| is_elem(*n, name))
        .and_then(|n| n.text().map(str::to_string))
}

/// `SegmentTemplate` 的 `media`/`initialization` 两个属性。
#[derive(Debug, Clone, Default)]
struct Template {
    media: Option<String>,
    initialization: Option<String>,
    start_number: u64,
    timescale: u64,
    duration: Option<u64>,
}

fn segment_template(node: roxmltree::Node<'_, '_>) -> Result<Option<Template>, DashError> {
    let Some(t) = node.children().find(|n| is_elem(*n, "SegmentTemplate")) else {
        return Ok(None);
    };
    Ok(Some(Template {
        media: t.attribute("media").map(str::to_string),
        initialization: t.attribute("initialization").map(str::to_string),
        // `startNumber` 缺省是 1（不是 0）：写成 0 会让 `$Number$` 拼出的
        // 第一片名字差一，整条流从第一个分片开始就 404。
        start_number: t
            .attribute("startNumber")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        timescale: t
            .attribute("timescale")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        duration: t.attribute("duration").and_then(|v| v.parse().ok()),
    }))
}

/// `SegmentList` 里的 `<SegmentURL>` 列表 + `Initialization`。
#[derive(Debug, Clone, Default)]
struct SegmentListInfo {
    init: Option<String>,
    init_range: Option<String>,
    urls: Vec<(String, Option<String>)>,
    timescale: u64,
    duration: Option<u64>,
}

fn segment_list(node: roxmltree::Node<'_, '_>) -> Option<SegmentListInfo> {
    let list = node.children().find(|n| is_elem(*n, "SegmentList"))?;
    let init_node = list.children().find(|n| is_elem(*n, "Initialization"));
    let urls = list
        .children()
        .filter(|n| is_elem(*n, "SegmentURL"))
        .filter_map(|n| {
            n.attribute("media")
                .map(|m| (m.to_string(), n.attribute("mediaRange").map(str::to_string)))
        })
        .collect();
    Some(SegmentListInfo {
        init: init_node.and_then(|n| n.attribute("sourceURL").map(str::to_string)),
        init_range: init_node.and_then(|n| n.attribute("range").map(str::to_string)),
        urls,
        timescale: list
            .attribute("timescale")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        duration: list.attribute("duration").and_then(|v| v.parse().ok()),
    })
}

fn has_segment_base(node: roxmltree::Node<'_, '_>) -> bool {
    node.children().any(|n| is_elem(n, "SegmentBase"))
        || node
            .children()
            .filter(|n| is_elem(*n, "Representation"))
            .any(|r| r.children().any(|n| is_elem(n, "SegmentBase")))
}

fn timeline(node: roxmltree::Node<'_, '_>) -> Result<Option<Vec<TimelineEntry>>, DashError> {
    // `SegmentTimeline` 在规范里是 `SegmentTemplate` / `SegmentList` 的**子元素**，
    // 不是 AdaptationSet 的直接子元素。第一版只找直接子节点，结果所有带时间轴的
    // MPD 都被判成「既没时间轴也没 @duration」——这里三种位置都找一遍。
    let tl = node
        .children()
        .find(|n| is_elem(*n, "SegmentTimeline"))
        .or_else(|| {
            node.children()
                .filter(|n| is_elem(*n, "SegmentTemplate") || is_elem(*n, "SegmentList"))
                .find_map(|c| c.children().find(|n| is_elem(*n, "SegmentTimeline")))
        });
    let Some(tl) = tl else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for s in tl.children().filter(|n| is_elem(*n, "S")) {
        let duration = s
            .attribute("d")
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| DashError::BadTemplate("SegmentTimeline 的 <S> 缺 @d".to_string()))?;
        out.push(TimelineEntry {
            start: s.attribute("t").and_then(|v| v.parse().ok()),
            duration,
            // `@r` 缺省 0（只出现一次）。`r="-1"` 无法用 u64 表示，记成
            // `u64::MAX` 由 `expand_timeline` 按 period 时长收敛。
            repeat: match s.attribute("r") {
                Some("-1") => u64::MAX,
                Some(v) => v.parse().unwrap_or(0),
                None => 0,
            },
        });
    }
    Ok(Some(out))
}

type BuiltSegments = Option<(Option<String>, Option<String>, Vec<DashSegment>)>;

/// 分片展开的时间基准：period 时长（静态）或直播可用窗口（动态）。
#[derive(Debug, Clone, Copy)]
struct SegmentClock {
    /// `Period@duration`（缺省 0，表示未知）。
    period_ms: u64,
    /// 直播可用窗口；静态清单为 `None`。
    live_window: Option<LiveWindow>,
}

fn build_segments(
    base: &str,
    rep_id: &str,
    bandwidth: u64,
    tmpl: Option<Template>,
    list: Option<SegmentListInfo>,
    timeline: Option<Vec<TimelineEntry>>,
    clock: SegmentClock,
) -> Result<BuiltSegments, DashError> {
    // 优先 SegmentList：它逐条列 URL，不需要猜。
    if let Some(l) = list.filter(|l| !l.urls.is_empty()) {
        let scale = l.timescale.max(1);
        let mut segments = Vec::with_capacity(l.urls.len());
        let durations = match &timeline {
            Some(t) => expand_timeline(t, scale, clock.period_ms, clock.live_window, false)?,
            None => Vec::new(),
        };
        // 没有时间轴时用 `@duration` 均分；连 `@duration` 都没有就是未知时长。
        let fallback_ms = l.duration.map(|d| d.saturating_mul(1000) / scale);
        for (i, (media, range)) in l.urls.iter().enumerate() {
            let duration_ms = durations
                .get(i)
                .map(|(_, d, _)| *d)
                .or(fallback_ms)
                .unwrap_or(0);
            segments.push(DashSegment {
                url: join_url(base, media)?,
                duration_ms,
                byte_range: range.clone(),
            });
        }
        if segments.len() > MAX_FRAGMENTS {
            return Err(DashError::TooManyFragments(segments.len()));
        }
        let init = match &l.init {
            Some(u) => Some(join_url(base, u)?),
            None => None,
        };
        return Ok(Some((init, l.init_range.clone(), segments)));
    }

    let Some(t) = tmpl.filter(|t| t.media.is_some()) else {
        return Ok(None);
    };
    let media = t.media.clone().unwrap_or_default();
    let scale = t.timescale.max(1);
    let init = match &t.initialization {
        Some(u) => Some(join_url(
            base,
            &expand_template(u, rep_id, t.start_number, 0, bandwidth)?,
        )?),
        None => None,
    };

    let mut segments = Vec::new();
    match &timeline {
        Some(tl) if !tl.is_empty() => {
            let expanded = expand_timeline(tl, scale, clock.period_ms, clock.live_window, true)?;
            for (time, duration_ms, ordinal) in &expanded {
                let number = t.start_number.saturating_add(*ordinal);
                segments.push(DashSegment {
                    url: join_url(
                        base,
                        &expand_template(&media, rep_id, number, *time, bandwidth)?,
                    )?,
                    duration_ms: *duration_ms,
                    byte_range: None,
                });
            }
        }
        _ => {
            // 没有时间轴：靠 `@duration` 与 period 时长算出片数。
            let Some(dur) = t.duration else {
                return Err(DashError::BadTemplate(
                    "SegmentTemplate 既没有 SegmentTimeline 也没有 @duration".to_string(),
                ));
            };
            let seg_ms = dur.saturating_mul(1000) / scale;
            if seg_ms == 0 {
                return Err(DashError::BadTemplate(
                    "SegmentTemplate 的 @duration 折算后为 0ms".to_string(),
                ));
            }
            // 只有 `@duration` 时：
            // - 动态清单（有可用窗口）：按「已完成片数」算出真实 `$Number$` 区间，
            //   只展开窗口内的分片——这是直播 DASH 每轮能拿到新片的关键；
            // - 静态清单（有 period 时长）：从 `startNumber` 起展开全集；
            // - 两者都没有：只生成一片，宁可能播出第一片，也不要凭空造一个
            //   巨大的片数（直播场景 period 常不写时长）。
            let (first_index, count) = match clock.live_window.filter(|_| clock.period_ms == 0) {
                Some(w) => {
                    let done = w.end_ms / seg_ms;
                    if done == 0 {
                        (0u64, 1usize)
                    } else {
                        // 清单没写 timeShiftBufferDepth 时只取最近 3 片：
                        // 每轮都会重拉 MPD，取多了只是白耗带宽。
                        let depth = if w.depth_ms > 0 {
                            w.depth_ms
                        } else {
                            seg_ms.saturating_mul(3)
                        };
                        let span = (depth / seg_ms).saturating_add(1);
                        let last = done - 1;
                        let first = last.saturating_sub(span.saturating_sub(1));
                        (first, (last - first + 1) as usize)
                    }
                }
                None if clock.period_ms == 0 => (0, 1),
                None => (0, (clock.period_ms.div_ceil(seg_ms)) as usize),
            };
            if count > MAX_FRAGMENTS {
                return Err(DashError::TooManyFragments(count));
            }
            for i in 0..count {
                let index = first_index.saturating_add(i as u64);
                let number = t.start_number.saturating_add(index);
                let time = index.saturating_mul(dur);
                segments.push(DashSegment {
                    url: join_url(
                        base,
                        &expand_template(&media, rep_id, number, time, bandwidth)?,
                    )?,
                    duration_ms: seg_ms,
                    byte_range: None,
                });
            }
        }
    }
    if segments.is_empty() {
        return Err(DashError::NoStreams);
    }
    Ok(Some((init, None, segments)))
}

/// 把 `raw` 解析成相对 `base` 的绝对 URL。
///
/// 与 `url` crate 的 `join` 语义一致，但**容忍 base 没有目录部分**
/// （`https://x.com` 拼 `a/b.mp4` 要得到 `https://x.com/a/b.mp4`，
/// 而 `Url::join` 在 base 无尾斜杠时把最后一段当文件名吃掉）。
fn join_url(base: &str, raw: &str) -> Result<String, DashError> {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok(raw.to_string());
    }
    let parsed = url::Url::parse(base)
        .map_err(|e| DashError::BadTemplate(format!("基准地址无法解析 {base}：{e}")))?;
    // `Url::join` 对 `/abs/path` 与相对路径都按 RFC 3986 处理，是我们要的；
    // 只有 base 本身没有尾斜杠且被当成文件名的情形需要补一次。
    if let Ok(joined) = parsed.join(raw) {
        return Ok(joined.to_string());
    }
    let mut b = base.to_string();
    if !b.ends_with('/') {
        b.push('/');
    }
    url::Url::parse(&b)
        .and_then(|u| u.join(raw))
        .map(|u| u.to_string())
        .map_err(|e| DashError::BadTemplate(format!("拼接地址失败 {base} + {raw}：{e}")))
}

impl DashSegment {
    /// 把 `mediaRange="a-b"`（闭区间）解析成 [`ByteRange`]。
    ///
    /// DASH 的 `mediaRange` 与 HTTP `Range` 头都是闭区间，所以长度是
    /// `b - a + 1`。写成 `b - a` 会让每个分片少取一个字节，而少的那一字节
    /// 恰好是 MP4 box 长度字段的末尾——解复用器会报「box 长度超出文件」。
    pub fn byte_range(&self) -> Option<crate::m3u8::ByteRange> {
        let raw = self.byte_range.as_deref()?;
        let (a, b) = raw.split_once('-')?;
        let start = a.trim().parse::<u64>().ok()?;
        let end = b.trim().parse::<u64>().ok()?;
        if end < start {
            return None;
        }
        Some(crate::m3u8::ByteRange {
            length: end - start + 1,
            offset: Some(start),
        })
    }
}

impl DashStream {
    /// 转成与 HLS 同形的 [`MediaPlaylist`]，直接喂现有分片下载引擎。
    ///
    /// # 为什么能转
    ///
    /// 下载引擎关心的只有四件事：`seq` 单调、`url` 绝对、`duration_ms`、
    /// 可选的 `byte_range`/`init`/`key`。DASH 与 HLS 的差别全在**寻址**
    /// （`SegmentTemplate` vs `EXTINF` 列表），寻址一旦展开成列表，两者就
    /// 没有区别了。所以「复用引擎」不是省事，是本来就该复用——另写一个
    /// 下载器只会多一份并发/重试/落盘的 bug。
    ///
    /// # `init` 只挂在第一片上
    ///
    /// [`HlsSegment::init`] 的语义是「**仅在 init 发生变化时**为 `Some`」，
    /// 而 DASH 的初始化段整条流只有一个。挂到每一片上会让写线程每片都重写
    /// 一次 `ftyp+moov`，成品里出现 N 个初始化段，播放器播到第二个就停。
    ///
    /// # `end_list` 跟随清单类型
    ///
    /// 静态 MPD 展开出的分片集合就是全集，标 `true`（VOD）；
    /// `@type="dynamic"` 只能看到滚动窗口，标 `false`，让 session 继续轮询、
    /// 由上层每轮重拉 MPD 取增量。
    pub fn to_media_playlist(&self, media_sequence: u64) -> crate::m3u8::MediaPlaylist {
        let segments = self
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| crate::m3u8::HlsSegment {
                seq: media_sequence.saturating_add(i as u64),
                url: s.url.clone(),
                duration_ms: s.duration_ms,
                byte_range: s.byte_range(),
                discontinuity: false,
                // 首片带 init，其余沿用。
                init: if i == 0 { self.init.clone() } else { None },
                // DASH 的加密在 `ContentProtection` 里声明（`mp4protection`/
                // `cenc:default_KID`），密钥通过 `cenc:pssh` 走 DRM 许可证交换，
                // 与 HLS 的 `EXT-X-KEY`（一个 URL 直接给 16 字节密钥）不是同一
                // 套机制。这里不填，让上层在遇到 `ContentProtection` 时明确
                // 报「加密 DASH 暂不支持」而不是拿空 key 去解出一堆垃圾。
                key: None,
                // BIGO 保护头只存在于 HLS 清单，DASH 分片没有该标记。
                bigo_web_protection: None,
            })
            .collect();
        crate::m3u8::MediaPlaylist {
            version: None,
            // `EXT-X-TARGETDURATION` 的语义是「最大分片时长（秒，向上取整）」，
            // 缺了它 session 会按最长分片自己算，这里直接给算好的值。
            target_duration_ms: self
                .segments
                .iter()
                .map(|s| s.duration_ms)
                .max()
                .unwrap_or(0),
            media_sequence,
            discontinuity_sequence: None,
            segments,
            end_list: !self.dynamic,
            playlist_type: if self.dynamic {
                None
            } else {
                Some("VOD".to_string())
            },
        }
    }
}

/// 从多个 Representation 里挑一条：优先最高 `bandwidth`。
///
/// 与 HLS 的 [`crate::m3u8::VariantPolicy`] 不同，这里不做「最接近某高度」——
/// DASH 的 `height` 在音轨上是空的，混在一起比会让音轨永远选不中。
pub fn select_best(streams: &[DashStream], video: bool) -> Option<&DashStream> {
    streams
        .iter()
        .filter(|s| if video { s.is_video() } else { s.is_audio() })
        .max_by_key(|s| s.bandwidth)
}

/// 按 `mimeType` 分组统计（诊断用：看清 MPD 里到底给了哪几条轨）。
pub fn stream_summary(streams: &[DashStream]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for s in streams {
        *out.entry(s.mime_type.clone()).or_insert(0) += 1;
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const MPD_TEMPLATE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="seg-$Number%05d$.m4s" initialization="init-$Bandwidth$.mp4"
                       startNumber="1" timescale="1000" duration="2000"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.64001f"/>
      <Representation id="v2" bandwidth="3000000" width="1920" height="1080" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <SegmentTemplate media="a-$Number$.m4s" initialization="a-init.mp4"
                       startNumber="1" timescale="1000" duration="2000"/>
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    fn parse_template_mpd() -> Vec<DashStream> {
        parse_mpd(MPD_TEMPLATE, "https://cdn.example.com/path/manifest.mpd").unwrap()
    }

    #[test]
    fn duration_parses_iso8601_forms() {
        assert_eq!(parse_duration_ms("PT10S").unwrap(), 10_000);
        assert_eq!(parse_duration_ms("PT1H2M3.5S").unwrap(), 3_723_500);
        assert_eq!(parse_duration_ms("P1DT2H").unwrap(), 93_600_000);
        assert_eq!(parse_duration_ms("PT0.5S").unwrap(), 500);
        // 负值与 0 都按 0 处理：分片展开时它们只影响「要不要继续」。
        assert_eq!(parse_duration_ms("-PT5S").unwrap(), 0);
        assert_eq!(parse_duration_ms("PT0S").unwrap(), 0);
        assert!(parse_duration_ms("10S").is_err());
        assert!(parse_duration_ms("").is_err());
    }

    #[test]
    fn template_expands_number_with_padding() {
        let url = expand_template("seg-$Number%05d$.m4s", "v1", 42, 0, 0).unwrap();
        assert_eq!(url, "seg-00042.m4s");
        let url = expand_template("$RepresentationID$/$Time$.m4s", "v1", 1, 9000, 0).unwrap();
        assert_eq!(url, "v1/9000.m4s");
    }

    #[test]
    fn template_keeps_literal_dollar() {
        assert_eq!(expand_template("a$$b", "v", 1, 0, 0).unwrap(), "a$b");
    }

    #[test]
    fn unknown_placeholder_is_rejected() {
        // 静默保留 `$Foo$` 会让请求带字面占位符出去，服务端 404 且日志看不出根因。
        assert!(expand_template("$Foo$.m4s", "v", 1, 0, 0).is_err());
        assert!(expand_template("$Number", "v", 1, 0, 0).is_err());
        assert!(expand_template("$Number%5d$", "v", 1, 0, 0).is_err());
    }

    #[test]
    fn template_mpd_expands_every_representation() {
        let streams = parse_template_mpd();
        assert_eq!(streams.len(), 3);
        let v2 = streams
            .iter()
            .find(|s| s.representation_id == "v2")
            .unwrap();
        assert!(v2.is_video());
        assert_eq!(v2.resolution, Some((1920, 1080)));
        assert_eq!(
            v2.init.as_deref(),
            Some("https://cdn.example.com/path/init-3000000.mp4")
        );
        assert_eq!(v2.segments.len(), 5, "10s / 2s = 5 片");
        assert_eq!(
            v2.segments[0].url,
            "https://cdn.example.com/path/seg-00001.m4s"
        );
        assert_eq!(v2.segments[0].duration_ms, 2000);
        assert_eq!(v2.total_duration_ms(), 10_000);
    }

    #[test]
    fn audio_track_is_selected_separately() {
        let streams = parse_template_mpd();
        let best = select_best(&streams, true).unwrap();
        assert_eq!(best.representation_id, "v2");
        let audio = select_best(&streams, false).unwrap();
        assert_eq!(audio.representation_id, "a1");
        assert_eq!(audio.lang.as_deref(), Some("en"));
    }

    #[test]
    fn timeline_drives_time_based_urls() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT6S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="t-$Time$.m4s" timescale="1000">
        <SegmentTimeline>
          <S t="0" d="2000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        let s = &streams[0];
        assert_eq!(s.segments.len(), 3, "r=2 表示额外重复两次，共 3 段");
        assert_eq!(s.segments[0].url, "https://cdn.example.com/t-0.m4s");
        assert_eq!(s.segments[1].url, "https://cdn.example.com/t-2000.m4s");
        assert_eq!(s.segments[2].url, "https://cdn.example.com/t-4000.m4s");
        assert!(s.segments.iter().all(|x| x.duration_ms == 2000));
    }

    #[test]
    fn timeline_r_minus_one_expands_until_period_end() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT6S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="t-$Time$.m4s" timescale="1000">
        <SegmentTimeline>
          <S t="0" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        assert_eq!(streams[0].segments.len(), 3, "r=-1 要展开到 period 末尾");
    }

    #[test]
    fn dynamic_timeline_r_minus_one_uses_live_window() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
    availabilityStartTime="2024-01-01T00:00:00Z" publishTime="2024-01-01T00:01:00Z"
    timeShiftBufferDepth="PT10S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="seg-$Number%05d$.m4s" timescale="1000" startNumber="1">
        <SegmentTimeline>
          <S t="0" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        let s = &streams[0];
        assert_eq!(
            s.segments.len(),
            5,
            "动态 r=-1 只保留直播窗口内分片（60000ms 末端 - 10s 回看）"
        );
        assert_eq!(
            s.segments[0].url, "https://cdn.example.com/seg-00026.m4s",
            "窗口裁剪后 $Number$ 仍须是真实片号（不能从 1 重数）"
        );
        assert_eq!(
            s.segments.last().unwrap().url,
            "https://cdn.example.com/seg-00030.m4s"
        );
    }

    #[test]
    fn segment_list_uses_explicit_urls() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="audio/mp4">
      <SegmentList timescale="1000" duration="1000">
        <Initialization sourceURL="init.mp4"/>
        <SegmentURL media="s1.m4s"/>
        <SegmentURL media="s2.m4s" mediaRange="0-999"/>
      </SegmentList>
      <Representation id="a" bandwidth="64000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/x/m.mpd").unwrap();
        let s = &streams[0];
        assert_eq!(
            s.init.as_deref(),
            Some("https://cdn.example.com/x/init.mp4")
        );
        assert_eq!(s.segments.len(), 2);
        assert_eq!(s.segments[1].byte_range.as_deref(), Some("0-999"));
        assert_eq!(s.segments[0].duration_ms, 1000);
    }

    #[test]
    fn segment_base_is_reported_not_silently_empty() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v" bandwidth="1">
        <SegmentBase indexRange="0-999"><Initialization range="0-99"/></SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert_eq!(
            parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap_err(),
            DashError::SegmentBaseUnsupported
        );
    }

    #[test]
    fn text_tracks_are_skipped() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="text/vtt">
      <SegmentTemplate media="$Number$.vtt" duration="1000" timescale="1000"/>
      <Representation id="sub" bandwidth="1"/>
    </AdaptationSet>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="$Number$.m4s" duration="1000" timescale="1000"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].representation_id, "v");
    }

    #[test]
    fn mpd_level_base_url_rewrites_prefix() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>https://real.example.com/media/</BaseURL>
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="$Number$.m4s" duration="1000" timescale="1000"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://edge.example.com/m.mpd").unwrap();
        assert_eq!(
            streams[0].segments[0].url,
            "https://real.example.com/media/1.m4s"
        );
    }

    #[test]
    fn period_without_duration_yields_one_segment() {
        // 直播 MPD 常不写 mediaPresentationDuration。此时靠 @duration 凭空
        // 算片数会造出一大堆 404，只生成一片让上层按实际拉到的内容判断。
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="$Number$.m4s" duration="2000" timescale="1000"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        assert_eq!(streams[0].segments.len(), 1);
    }

    #[test]
    fn utc_timestamps_parse_to_epoch_ms() {
        assert_eq!(parse_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_utc_ms("2024-01-01T00:00:00.5Z"),
            Some(1_704_067_200_500)
        );
        assert_eq!(parse_utc_ms("2024-01-01T00:00:00"), None, "必须带 Z");
        assert_eq!(parse_utc_ms("bad"), None);
    }

    #[test]
    fn dynamic_mpd_uses_publish_window() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"
    availabilityStartTime="2024-01-01T00:00:00Z" publishTime="2024-01-01T00:01:00Z"
    timeShiftBufferDepth="PT10S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="seg-$Number%05d$.m4s" timescale="1000" duration="2000" startNumber="1"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/live.mpd").unwrap();
        let s = &streams[0];
        assert!(s.dynamic, "type=dynamic 必须被识别");
        // 60s 已发布 / 2s 一片 = 30 片完成；回看 10s + 1 片余量 = 最近 6 片。
        assert_eq!(s.segments.len(), 6);
        assert_eq!(s.segments[0].url, "https://cdn.example.com/seg-00025.m4s");
        assert_eq!(s.segments[5].url, "https://cdn.example.com/seg-00030.m4s");
        let pl = s.to_media_playlist(0);
        assert!(!pl.end_list, "直播 DASH 不能标 ENDLIST");
        assert!(pl.playlist_type.is_none());
    }

    #[test]
    fn static_mpd_stays_vod() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT4S">
  <Period><AdaptationSet mimeType="video/mp4">
    <SegmentTemplate media="$Number$.m4s" timescale="1000" duration="2000"/>
    <Representation id="v" bandwidth="1"/>
  </AdaptationSet></Period>
</MPD>"#;
        let s = &parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap()[0];
        assert!(!s.dynamic);
        assert_eq!(s.segments.len(), 2);
        assert!(s.to_media_playlist(0).end_list);
    }

    #[test]
    fn template_without_timeline_or_duration_is_rejected() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate media="$Number$.m4s" timescale="1000"/>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        assert!(matches!(
            parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap_err(),
            DashError::BadTemplate(_)
        ));
    }

    #[test]
    fn non_mpd_root_is_rejected() {
        assert_eq!(
            parse_mpd("<html/>", "https://x/").unwrap_err(),
            DashError::NotMpd
        );
        assert!(matches!(
            parse_mpd("not xml", "https://x/").unwrap_err(),
            DashError::Xml(_)
        ));
    }

    #[test]
    fn empty_mpd_is_rejected() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><Period/></MPD>"#;
        assert_eq!(
            parse_mpd(mpd, "https://x/").unwrap_err(),
            DashError::NoStreams
        );
    }

    #[test]
    fn absolute_segment_urls_are_kept() {
        let mpd = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentList duration="1000" timescale="1000">
        <SegmentURL media="https://other.example.com/abs.m4s"/>
      </SegmentList>
      <Representation id="v" bandwidth="1"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let streams = parse_mpd(mpd, "https://cdn.example.com/m.mpd").unwrap();
        assert_eq!(
            streams[0].segments[0].url,
            "https://other.example.com/abs.m4s"
        );
    }

    #[test]
    fn stream_summary_counts_by_mime() {
        let streams = parse_template_mpd();
        let summary = stream_summary(&streams);
        assert_eq!(summary.get("video/mp4"), Some(&2));
        assert_eq!(summary.get("audio/mp4"), Some(&1));
    }

    #[test]
    fn media_range_becomes_inclusive_byte_range() {
        let seg = DashSegment {
            url: "u".to_string(),
            duration_ms: 0,
            byte_range: Some("100-199".to_string()),
        };
        let r = seg.byte_range().unwrap();
        // 闭区间 100..=199 是 100 字节。写成 199-100 会少取一字节，
        // 而少的那个字节正好是 MP4 box 长度字段的末尾。
        assert_eq!(r.length, 100);
        assert_eq!(r.offset, Some(100));
        assert_eq!(r.range_header(0), "bytes=100-199");
        // 反向区间与坏格式都不产出 Range，让上层整段取。
        assert!(DashSegment {
            url: "u".to_string(),
            duration_ms: 0,
            byte_range: Some("200-100".to_string()),
        }
        .byte_range()
        .is_none());
        assert!(DashSegment {
            url: "u".to_string(),
            duration_ms: 0,
            byte_range: Some("oops".to_string()),
        }
        .byte_range()
        .is_none());
    }

    #[test]
    fn stream_converts_to_hls_shaped_playlist() {
        let streams = parse_template_mpd();
        let v2 = streams
            .iter()
            .find(|s| s.representation_id == "v2")
            .unwrap();
        let pl = v2.to_media_playlist(7);
        assert_eq!(pl.segments.len(), 5);
        assert_eq!(pl.media_sequence, 7);
        assert_eq!(pl.segments[0].seq, 7);
        assert_eq!(pl.segments[4].seq, 11);
        assert_eq!(pl.target_duration_ms, 2000);
        assert!(pl.end_list, "MPD 是静态清单，分片集合即全集");
        // init 只挂首片：挂到每片会让成品里出现 N 个初始化段。
        assert!(pl.segments[0].init.is_some());
        assert!(pl.segments[1..].iter().all(|s| s.init.is_none()));
        assert!(pl.segments.iter().all(|s| s.key.is_none()));
    }
}
