//! HLS 生产取流实现（`docs/1-架构/03-目录结构.md` §2 `capture/src/hls.rs`）。
//!
//! [`crate::session`] 只定义 [`PlaylistSource`] / [`SegmentFetcher`] 两个 trait，
//! 刻意不带任何 HTTP 实现——那会让录制内核绑死在具体客户端上，单测也就无法
//! 用固定字节流跑完整主循环。本模块补上生产实现，两件事：
//!
//! 1. [`HttpPlaylistSource`]：拉清单 → 解析 → **master 自动选变体**再拉一次；
//! 2. [`HttpSegmentFetcher`]：解析 `#EXT-X-KEY` → 取回密钥（含鲍鱼 33B 密文还原）
//!    → 交给 [`crate::segment::SegmentDownloader`] 下载 + 解密 + 落盘。
//!
//! # 密钥为什么由 fetcher 解析而不是 session
//!
//! `#EXT-X-KEY` 给的是**密钥地址**（`URI=`），取回它是一次网络请求。session 的
//! 主循环里没有任何 HTTP 能力（这是它可被纯单测的前提），而 fetcher 恰好已经
//! 拿着客户端。所以 [`DownloadJob`] 携带原始的 `HlsKey`（[`DownloadJob::key_spec`]），
//! 由 fetcher 取回并**按 URI 缓存**——一个 4 小时的直播有上千个分片，全指向同一个
//! key URI，不缓存就是上千次重复请求，必然触发 CDN 限流。
//!
//! # 为什么密钥取不回要判「永久跳过」而不是重试
//!
//! 密钥错/密钥接口 403 重试一百次还是错。分片下载本身有 3 次重试（
//! `SegmentDownloader`），但密钥这一层错了就直接把该分片记成
//! `Skipped{reason}`，走 session 的永久失效 → 记 GAP 路径。继续重试只会把
//! 整段录制拖死（09§6.5.3）。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use vigilrec_contract::KeyDecoder;
use vigilrec_media::ingest::IngestError;
use vigilrec_media::m3u8::{
    parse_playlist, restore_bigo_web_protection, select_variant, HlsKey, KeyMethod, MasterPlaylist,
    MouflonKeys, Playlist, Variant, VariantPolicy, MAX_PLAYLIST_BYTES,
};
use vigilrec_net::{CdnCandidate, CdnRacer, Headers, HttpClient};

use crate::concurrency::{MAX_DOWNLOAD_CONCURRENCY, MIN_DOWNLOAD_CONCURRENCY};
use crate::limiter::{CancelFlag, DownloadRateLimiter};
use crate::segment::{SegmentDownloader, SegmentKey, SegmentOutcome, SegmentRequest};
use crate::session::{
    DownloadJob, FetchedPlaylist, PlaylistRefresh, PlaylistSource, SegmentFetcher,
};

/// 重新解析清单 URL 的注入点。
///
/// 平台 API 在 `sources` / `app` 层，`capture` 不反向认识平台；装配层把
/// 「重新探活 + resolve 出播放地址」包成这个 trait 注进来。默认没有注入时
/// 预热/响应式刷新退化为 `Unsupported`（DASH 等无需此能力）。
#[async_trait]
pub trait PlaylistResolver: Send + Sync {
    /// 重新解析一次。
    async fn re_resolve(&self) -> PlaylistRefresh;

    /// 强制「完整解析」：忽略轻量刷新缓存，重新向平台要一次地址。
    ///
    /// 默认等同 [`Self::re_resolve`]。平台适配器可覆盖为「不走轻量换址、
    /// 直接完整 probe」——清单停更时轻量路径常拿回同一个地址，只有完整
    /// 解析才等价于用户手动「停止再开始」（实测 SOOP 只有后者能续上）。
    async fn re_resolve_fresh(&self) -> PlaylistRefresh {
        self.re_resolve().await
    }
}

/// 下载一个 init 段（预热与任务内取共用）。
///
/// 用放宽了「小分片」阈值的下载器：init 只有 ~1KB，按媒体分片阈值会被
/// 误判成残体；其余重试/竞速/超时策略不变。
async fn fetch_init_bytes(
    client: &dyn HttpClient,
    headers: &Headers,
    downloader: &SegmentDownloader,
    url: &str,
    limiter: &DownloadRateLimiter,
    cancel: &CancelFlag,
) -> Result<Vec<u8>, String> {
    let req = SegmentRequest::new(url.to_string(), 0).with_headers(headers.clone());
    let outcome = downloader
        .download_to_memory(client, &req, limiter, cancel, None)
        .await;
    match outcome {
        SegmentOutcome::Downloaded { data, .. } if !data.is_empty() => Ok(data),
        SegmentOutcome::Downloaded { .. } => Err("init 段为空".to_string()),
        SegmentOutcome::Skipped { reason, .. } => Err(reason),
        SegmentOutcome::Cancelled => Err("init 段获取被取消".to_string()),
    }
}

/// 清单请求默认 `Accept`。
///
/// 有的 CDN 在没有 `Accept` 时会回 `text/html` 的错误页（状态码仍是 200），
/// 解析器只会报「不是清单」，排查时看不出是内容协商的问题。
pub const PLAYLIST_ACCEPT: &str = "*/*";

/// 缺省分片并发：与仓库自带 `config.yml` / `config.example.yml` 的
/// `recorder.segment_concurrency` 保持一致。装配层可通过
/// [`HttpSegmentFetcher::with_adaptive_concurrency`] 注入真实配置值，
/// 注入值同时作为自适应控制器的初始并发与上限。
pub const DEFAULT_SEGMENT_CONCURRENCY: usize = 4;

/// 自适应观察窗口：最近 N 个分片的成功/失败与下载耗时。
pub const ADAPTIVE_WINDOW: usize = 32;

/// 慢链路阈值（毫秒）：窗口平均耗时超过它说明链路吃紧，收缩并发。
pub const ADAPTIVE_SLOW_MS: f64 = 1_500.0;

/// 快链路阈值（毫秒）：窗口平均耗时低于它且失败率很低时，加性增并发。
pub const ADAPTIVE_FAST_MS: f64 = 600.0;

/// 自适应决策的近期窗口统计。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveStats {
    /// 最近窗口的失败率（无样本为 0）。
    pub failure_rate: f64,
    /// 最近窗口的平均分片下载耗时（毫秒，无样本为 0）。
    pub avg_duration_ms: f64,
}

/// 按最近失败率/下载耗时调整分片并发（纯函数，便于单测）。
///
/// AIMD 语义：失败是拥塞信号 → 乘性减半；单纯变慢 → 温和减 1；
/// 快且稳 → 加性增 1。`max` 来自配置，决策永远不会越过它。
pub fn adaptive_concurrency(current: usize, max: usize, stats: AdaptiveStats) -> usize {
    let max = max.clamp(MIN_DOWNLOAD_CONCURRENCY, MAX_DOWNLOAD_CONCURRENCY);
    let mut target = current.clamp(MIN_DOWNLOAD_CONCURRENCY, max);
    if stats.failure_rate >= 0.30 {
        // 乘性减：失败率上到 30% 说明链路/源已经在报警，快速退让。
        target = (target / 2).max(MIN_DOWNLOAD_CONCURRENCY);
    } else if stats.avg_duration_ms >= ADAPTIVE_SLOW_MS {
        // 慢但没失败：温和收缩，避免把 CDN 继续压满。
        target = target.saturating_sub(1).max(MIN_DOWNLOAD_CONCURRENCY);
    } else if stats.failure_rate <= 0.05
        && stats.avg_duration_ms > 0.0
        && stats.avg_duration_ms <= ADAPTIVE_FAST_MS
    {
        // 快且稳：加性增；无样本（avg=0）不增，保持配置初始值。
        target = target.saturating_add(1).min(max);
    }
    target.clamp(MIN_DOWNLOAD_CONCURRENCY, max)
}

#[derive(Debug, Default)]
struct AdaptiveState {
    samples: VecDeque<(bool, u64)>,
}

impl AdaptiveState {
    fn stats(&self) -> AdaptiveStats {
        if self.samples.is_empty() {
            return AdaptiveStats {
                failure_rate: 0.0,
                avg_duration_ms: 0.0,
            };
        }
        let failures = self.samples.iter().filter(|(ok, _)| !*ok).count();
        let total_ms: u64 = self.samples.iter().map(|(_, ms)| *ms).sum();
        AdaptiveStats {
            failure_rate: failures as f64 / self.samples.len() as f64,
            avg_duration_ms: total_ms as f64 / self.samples.len() as f64,
        }
    }
}

/// 分片并发自适应控制器。
///
/// 配置值同时作为初始并发与上限（见 [`AdaptiveController::new`]）。
/// 真实下载路径每轮清单拉取/每个分片下载都读取 [`AdaptiveController::decide`]
/// 的结果，并用信号量许可把决策落地——不是只算一个数放在那里。
#[derive(Debug)]
pub struct AdaptiveController {
    max: usize,
    target: AtomicUsize,
    state: Mutex<AdaptiveState>,
    sem: Arc<Semaphore>,
}

impl AdaptiveController {
    /// 配置值同时作为初始并发与上限。
    pub fn new(config_concurrency: usize) -> Self {
        Self::with_bounds(config_concurrency, config_concurrency)
    }

    /// 自定义初始并发与上限（上限仍受 [`MAX_DOWNLOAD_CONCURRENCY`] 钳制）。
    pub fn with_bounds(initial: usize, max: usize) -> Self {
        let max = max.clamp(MIN_DOWNLOAD_CONCURRENCY, MAX_DOWNLOAD_CONCURRENCY);
        let initial = initial.clamp(MIN_DOWNLOAD_CONCURRENCY, max);
        Self {
            max,
            target: AtomicUsize::new(initial),
            state: Mutex::new(AdaptiveState::default()),
            sem: Arc::new(Semaphore::new(initial)),
        }
    }

    /// 配置上限。
    pub fn max(&self) -> usize {
        self.max
    }

    /// 当前自适应决策（目标并发）。
    pub fn target(&self) -> usize {
        self.target.load(Ordering::Relaxed)
    }

    /// 最近窗口统计。
    pub fn stats(&self) -> AdaptiveStats {
        self.state.lock().stats()
    }

    /// 读取自适应决策：按最近失败率/下载耗时重算目标，并把许可数调整到目标。
    ///
    /// 在 AIMD 结果上再叠一层**网络压力否决**：代理探测已经判「吃紧/崩」时，
    /// 即使分片还没超时也不许把并发开满（见 [`vigilrec_net::NetworkPressure`]）。
    /// 压力解除后不在这里抬回去，仍由 AIMD 每片 +1 慢慢爬，避免二次冲击。
    pub fn decide(&self) -> usize {
        self.decide_with(vigilrec_net::network_pressure())
    }

    /// 指定水位下的决策（纯参数化入口，便于单测；生产走 [`Self::decide`]）。
    pub fn decide_with(&self, pressure: vigilrec_net::NetworkPressure) -> usize {
        let next = adaptive_concurrency(self.target(), self.max, self.stats());
        let capped = pressure.cap(next);
        self.set_target(capped);
        capped
    }

    /// 观察一个分片结果：成功/失败与耗时进窗口，随后重算决策。
    pub fn observe(&self, ok: bool, duration_ms: u64) {
        {
            let mut state = self.state.lock();
            state.samples.push_back((ok, duration_ms));
            while state.samples.len() > ADAPTIVE_WINDOW {
                state.samples.pop_front();
            }
        }
        self.decide();
    }

    /// 申请一个下载许可（阻塞直到可用）。信号量关闭时返回 `None`。
    pub async fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.sem.clone().acquire_owned().await.ok()
    }

    /// 当前可用许可数（诊断用）。
    pub fn available(&self) -> usize {
        self.sem.available_permits()
    }

    /// 把许可数调整到 `next`。缩容时 `forget` 多余许可（持有中的许可不受影响）。
    fn set_target(&self, next: usize) {
        self.target.store(next, Ordering::Relaxed);
        let current = self.sem.available_permits();
        if current < next {
            self.sem.add_permits(next - current);
        } else if current > next {
            let mut excess = current - next;
            while excess > 0 {
                match self.sem.clone().try_acquire_owned() {
                    Ok(p) => {
                        p.forget();
                        excess -= 1;
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

/// 一个 HLS 清单源。
pub struct HttpPlaylistSource {
    client: Arc<dyn HttpClient>,
    /// 当前清单地址。**可变**：预热刷新会在录制中换掉它（旧地址有 TTL，
    /// 失效后每一轮都失败，只能靠换新地址续上）。
    url: Mutex<String>,
    headers: Headers,
    /// MOUFLON 密钥表（`None` 时加密分片 URL 原样保留，由解析器报错）。
    keys: Option<Arc<MouflonKeys>>,
    /// master 变体选择策略。
    variant: VariantPolicy,
    /// 分片并发自适应控制器（与取回器共享时决策同源）。
    adaptive: Arc<AdaptiveController>,
    /// 跨 TLD 候选生成器（`None` 表示清单拉取不做候选竞速）。
    ///
    /// 由装配层注入 `vigilrec_sources::cdn::cdn_candidates_for`；本层不认识平台名，
    /// 只把清单 URL 交给生成器，返回空 vec 就走单腿（06§5.2）。
    candidates: Option<vigilrec_contract::CdnCandidateFn>,
    /// CDN 竞速器（含 ECH 腿）。`Some` 时清单拉取走两阶段竞速。
    racer: Option<Arc<CdnRacer>>,
    /// 平台注入的重新解析器（预热 / 响应式换 URL）。
    resolver: Option<Arc<dyn PlaylistResolver>>,
    /// 备用清单源（BIGO cdn_src 等）。首选源失败时按顺序轮换。
    alternates: Vec<String>,
    /// 失败源 -> 失败时刻，避免每轮清单轮询都重复打同一个死源。
    failed_sources: Mutex<HashMap<String, Instant>>,
    /// master 选中的变体 URL 与连续失败次数。
    ///
    /// **必须钉住**：直播 master 每轮重拉，若每次都按策略重选，带宽抖动会让
    /// 策略在不同档位间来回跳（这次 1080p 下次 720p），录制文件分辨率反复变化。
    /// 只有连续 `MAX_PIN_FAILURES` 次失败才允许重选。
    pin: Mutex<Option<VariantPin>>,
    /// 开播初期档位等待策略（只在首次选档生效）。
    quality_wait: QualityWait,
    /// 首次选档是否已完成。窗口只作用于第一次选档：录制中重选必须立刻出结果，
    /// 否则一次清单轮询被拖住就是实打实的缺口。
    first_selection_done: AtomicBool,
    /// 竞速闸门：正常轮询走单腿（稳定同一边缘），首轮 / 连续失败才启用跨 TLD 竞速。
    race_gate: Mutex<RaceGate>,
    /// 档位等待结果回调（装配层据此发事件）。
    quality_notice: Option<QualityNoticeFn>,
}

/// 清单竞速闸门。
///
/// 跨 TLD 竞速能绕开单节点故障，但**每轮都竞速**意味着每轮可能落到不同边缘：
/// 同一直播在不同边缘上的 `EXT-X-MEDIA-SEQUENCE` 并不同步，混着取就会表现为
/// 「分片序号回退 / 清单跳号」。因此只在首轮选路与连续失败时才竞速。
#[derive(Debug, Clone, Copy, Default)]
struct RaceGate {
    /// 是否成功拉到过清单。
    first_done: bool,
    /// 连续失败次数。
    failures: u32,
}

/// 连续失败多少次才允许跨 TLD 竞速换边缘。
const RACE_AFTER_FAILURES: u32 = 3;

/// 是否允许跨 TLD 竞速（纯函数，便于单测）。
fn should_race(g: &RaceGate) -> bool {
    !g.first_done || g.failures >= RACE_AFTER_FAILURES
}

/// 一次性诊断：清单是否属于 LL-HLS（含 `EXT-X-PART` / `EXT-X-PRELOAD-HINT`）。
///
/// 我们的解析器只认完整分片（`EXTINF`）。若上游给的是低延迟清单，完整分片要等
/// `PART` 汇总后才出现，表现为「清单长时间没有新片（stall）」——这正是 SOOP
/// 间歇停更的一种可能成因。只打一次，避免刷屏。
fn note_ll_hls_once(text: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static NOTED: AtomicBool = AtomicBool::new(false);
    if NOTED.load(Ordering::Relaxed) {
        return;
    }
    if text.contains("EXT-X-PART") || text.contains("EXT-X-PRELOAD-HINT") {
        NOTED.store(true, Ordering::Relaxed);
        tracing::warn!(
            bytes = text.len(),
            extinf = text.matches("#EXTINF").count(),
            parts = text.matches("#EXT-X-PART").count(),
            "清单含 LL-HLS 标签（EXT-X-PART / EXT-X-PRELOAD-HINT），完整分片需等汇总"
        );
    }
}

/// 已钉住的变体。
#[derive(Debug, Clone)]
struct VariantPin {
    url: String,
    failures: u32,
}

/// 连续失败多少次才放弃钉住、重新选档。
const MAX_PIN_FAILURES: u32 = 3;

/// 开播初期档位等待参数（对齐 fc2-live-dl `wait_for_quality_timeout` / `wait_poll_interval`）。
///
/// 直播刚开播时 master 常常先只挂低档变体，高档要过几秒才发布。若立刻按
/// 「最接近目标」选档开录，整场就只能录到低档；事后再切档又会在文件里留下
/// 分辨率接缝。所以只在**首次选档**时等待：窗口内出现目标档位就选它，窗口
/// 到期仍未出现则按最近可用档位降级（并回调 [`QualityOutcome::Downgraded`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QualityWait {
    /// 等待窗口（毫秒）；`0` = 关闭等待，立即按当前最近档位开录。
    pub window_ms: u64,
    /// 窗口内重拉 master 清单的间隔（毫秒），最小按 1ms 处理。
    pub poll_ms: u64,
}

impl QualityWait {
    /// 关闭等待。
    pub const OFF: Self = Self {
        window_ms: 0,
        poll_ms: 0,
    };

    /// 是否开启等待。
    pub fn is_on(&self) -> bool {
        self.window_ms > 0
    }
}

/// 档位等待结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualityOutcome {
    /// 窗口内等到了目标档位（或首次选档即达标）。
    TargetMet {
        /// 实际选中的档位标签。
        actual: String,
    },
    /// 窗口内没等到目标档位，已就近降级。
    Downgraded {
        /// 目标档位标签。
        target: String,
        /// 实际选中的档位标签。
        actual: String,
        /// 实际等待时长（毫秒）。
        waited_ms: u64,
    },
}

/// 档位等待结果回调（装配层据此发事件；`None` 时只写日志）。
pub type QualityNoticeFn = Arc<dyn Fn(QualityOutcome) + Send + Sync>;

/// 变体短标签：`720p@2500k`（有分辨率）/ `2500k`（无分辨率）。
fn variant_label(variant: &Variant) -> String {
    let kbps = variant.bandwidth / 1000;
    match variant.short_side() {
        Some(h) => format!("{h}p@{kbps}k"),
        None => format!("{kbps}k"),
    }
}

/// 选中变体是否已达目标档位（纯函数，便于离线单测）。
///
/// 只有 [`VariantPolicy::MaxHeight`] 带显式目标：选中变体短边 ≥ 目标才算到位；
/// 变体没有 `RESOLUTION` 时无从判断，按到位处理（不为未知信息白等一个窗口）。
/// `HighestBitrate` / `First` 没有目标档位概念，恒为到位、不进入等待。
pub fn variant_meets_target(policy: VariantPolicy, variant: &Variant) -> bool {
    match policy {
        VariantPolicy::MaxHeight(target) => variant.short_side().is_none_or(|h| h >= target),
        VariantPolicy::HighestBitrate | VariantPolicy::First => true,
    }
}

impl HttpPlaylistSource {
    /// 新建。
    pub fn new(
        client: Arc<dyn HttpClient>,
        url: impl Into<String>,
        headers: Headers,
        variant: VariantPolicy,
    ) -> Self {
        Self {
            client,
            url: Mutex::new(url.into()),
            headers,
            keys: None,
            variant,
            adaptive: Arc::new(AdaptiveController::new(DEFAULT_SEGMENT_CONCURRENCY)),
            candidates: None,
            racer: None,
            resolver: None,
            alternates: Vec::new(),
            failed_sources: Mutex::new(HashMap::new()),
            pin: Mutex::new(None),
            quality_wait: QualityWait::OFF,
            first_selection_done: AtomicBool::new(false),
            race_gate: Mutex::new(RaceGate::default()),
            quality_notice: None,
        }
    }

    /// 挂开播初期档位等待策略（`QualityWait::OFF` = 关闭）。
    pub fn with_quality_wait(mut self, wait: QualityWait) -> Self {
        self.quality_wait = wait;
        self
    }

    /// 挂档位等待结果回调（装配层据此发事件）；不挂时只写日志。
    pub fn with_quality_notice(
        mut self,
        f: impl Fn(QualityOutcome) + Send + Sync + 'static,
    ) -> Self {
        self.quality_notice = Some(Arc::new(f));
        self
    }

    /// 挂平台重新解析器（预热刷新 / CDN 失败后换 URL）。
    pub fn with_resolver(mut self, resolver: Arc<dyn PlaylistResolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// 挂备用清单源（首选源失败时轮换）。
    pub fn with_alternates(mut self, alternates: Vec<String>) -> Self {
        self.alternates = alternates;
        self
    }

    /// 挂 CDN 竞速器（清单拉取走两阶段竞速 + ECH 腿）。
    ///
    /// `candidates` 是跨 TLD 候选生成器；返回空 vec 时退化为单腿直取。
    pub fn with_cdn(
        mut self,
        candidates: vigilrec_contract::CdnCandidateFn,
        racer: Arc<CdnRacer>,
    ) -> Self {
        self.candidates = Some(candidates);
        self.racer = Some(racer);
        self
    }

    /// 挂 MOUFLON 密钥表。
    pub fn with_mouflon(mut self, keys: Arc<MouflonKeys>) -> Self {
        self.keys = Some(keys);
        self
    }

    /// 挂共享的自适应控制器（清单源与分片取回器共用同一份决策状态）。
    pub fn with_adaptive_controller(mut self, adaptive: Arc<AdaptiveController>) -> Self {
        self.adaptive = adaptive;
        self
    }

    /// 读取当前自适应分片并发决策。
    pub fn adaptive_concurrency(&self) -> usize {
        self.adaptive.decide()
    }

    /// 当前清单地址。
    pub fn url(&self) -> String {
        self.url.lock().clone()
    }

    /// 换清单地址（预热刷新用）。返回是否真的变了。
    ///
    /// 地址变化意味着旧 master 已失效，旧变体地址同样不可信：一并清掉钉住状态，
    /// 下一轮按新 master 重新选档。
    pub fn set_url(&self, url: impl Into<String>) -> bool {
        let mut guard = self.url.lock();
        let next = url.into();
        if *guard == next {
            return false;
        }
        *guard = next;
        *self.pin.lock() = None;
        true
    }

    /// 拉一个清单文本。
    async fn fetch_text(&self, url: &str) -> Result<String, IngestError> {
        let headers = self.playlist_headers();
        // 竞速策略：首轮或连续失败 `RACE_AFTER_FAILURES` 次才允许跨 TLD 竞速。
        // 正常轮询必须走单腿——不同边缘节点的 live 窗口序号不同步，每轮随机
        // 落到不同节点就会表现为「分片序号回退 / 清单跳号」。
        let race_now = should_race(&self.race_gate.lock());
        let racer = if race_now {
            self.racer.as_ref().filter(|_| self.candidates.is_some())
        } else {
            None
        };
        let resp = match racer {
            Some(racer) => {
                let cands = self.candidates.as_ref().map(|f| f(url)).unwrap_or_default();
                if cands.is_empty() {
                    self.client
                        .get(url, &headers)
                        .await
                        .map_err(|e| IngestError::Transport(e.to_string()))?
                } else {
                    // 源 URL + 跨 TLD 改写候选一起参加两阶段竞速；
                    // 清单验收要求 2xx 且确实是 m3u8（拒 HTML 错误页）。
                    let mut candidates = Vec::with_capacity(cands.len() + 1);
                    candidates.push(CdnCandidate::new("src", url));
                    candidates.extend(cands.into_iter().map(|(tld, u)| CdnCandidate::new(tld, u)));
                    let win = racer
                        .race(&candidates, &headers, |_tld, res, _ms| match res {
                            Ok(r) => r.is_success() && looks_like_playlist(&r.body),
                            Err(_) => false,
                        })
                        .await
                        .map_err(|e| {
                            IngestError::Transport(format!(
                                "清单 {} 拉取失败: {e}",
                                crate::hls::short_url(url)
                            ))
                        })?;
                    win.response
                }
            }
            None => self
                .client
                .get(url, &headers)
                .await
                .map_err(|e| IngestError::Transport(e.to_string()))?,
        };
        if !resp.is_success() {
            self.note_fetch(false);
            return Err(IngestError::Transport(format!(
                "清单 {} 返回 {}",
                crate::hls::short_url(url),
                resp.status
            )));
        }
        if resp.body.len() > MAX_PLAYLIST_BYTES {
            self.note_fetch(false);
            return Err(IngestError::Playlist(format!(
                "清单超过 {} 字节上限",
                MAX_PLAYLIST_BYTES
            )));
        }
        let text = resp
            .text()
            .map_err(|e| IngestError::Transport(format!("清单解码失败: {e}")))?;
        self.note_fetch(true);
        note_ll_hls_once(&text);
        Ok(text)
    }

    /// 清单请求头：禁缓存是硬要求。
    ///
    /// live 清单一旦被 CDN 边缘/中间代理缓存几秒，我们就会反复拿到同一份旧窗口，
    /// 表现为「清单不更新（stall）」「分片序号回退 / 清单跳号」。参考
    /// `refs/bigo-live-recorder` 对清单强制要求 `Cache-Control: no-cache`
    /// （其恢复测试甚至断言缺这个头会失败）。平台注入的同名头先剔除再补，
    /// 避免重复头被网关按第一个值处理。
    fn playlist_headers(&self) -> Headers {
        let mut headers: Headers = self
            .headers
            .iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("cache-control") && !k.eq_ignore_ascii_case("pragma")
            })
            .cloned()
            .collect();
        headers.push(("Accept".into(), PLAYLIST_ACCEPT.into()));
        headers.push(("Cache-Control".into(), "no-cache".into()));
        headers.push(("Pragma".into(), "no-cache".into()));
        headers
    }

    /// 记录一次清单拉取结果，驱动竞速闸门。
    fn note_fetch(&self, ok: bool) {
        let mut g = self.race_gate.lock();
        if ok {
            g.first_done = true;
            g.failures = 0;
        } else {
            g.failures = g.failures.saturating_add(1);
        }
    }
}

impl HttpPlaylistSource {
    /// 从指定清单地址拉一次并解析（含 master 变体选择）。
    async fn fetch_one(&self, url: &str) -> Result<FetchedPlaylist, IngestError> {
        // 生产调用点：真实 playlist 下载循环每轮都读取自适应决策
        // （近期失败率/下载耗时由分片取回器喂进同一个控制器）。
        let concurrency = self.adaptive.decide();
        tracing::trace!(concurrency, url = %short_url(url), "自适应分片并发决策");

        // 1) 已钉住变体：直接拉变体清单，不再重拉 master、不再重选。
        //    否则带宽抖动会让策略在不同档位间来回跳，录出多分辨率碎片。
        if let Some(pin_url) = self.pinned_url() {
            match self.fetch_text(&pin_url).await {
                Ok(text) => match parse_playlist(&text, &pin_url, self.keys.as_deref()) {
                    Ok(Playlist::Media(m)) => {
                        self.pin_succeeded();
                        return Ok(FetchedPlaylist::new(pin_url, m));
                    }
                    Ok(Playlist::Master(_)) => {
                        tracing::warn!(url = %short_url(&pin_url), "钉住的地址仍是 master，重新选档");
                    }
                    Err(e) => {
                        tracing::warn!(url = %short_url(&pin_url), error = %e, "钉住的变体清单解析失败");
                    }
                },
                Err(err) => {
                    tracing::warn!(url = %short_url(&pin_url), error = %err, "钉住的 HLS 变体拉取失败");
                }
            }
            if !self.pin_failed() {
                return Err(IngestError::Transport(format!(
                    "钉住的变体 {} 拉取失败，下一轮重试",
                    short_url(&pin_url)
                )));
            }
            tracing::warn!(url = %short_url(&pin_url), "钉住的变体连续失败，重新选档");
        }

        // 2) 正常路径：拉 master（或直接 media）并选档。
        let text = self.fetch_text(url).await?;
        let parsed = parse_playlist(&text, url, self.keys.as_deref())
            .map_err(|e| IngestError::Playlist(e.to_string()))?;

        match parsed {
            Playlist::Media(m) => {
                // 顶层就是 media：不存在变体可选，清掉可能残留的旧钉住状态。
                self.clear_pin();
                Ok(FetchedPlaylist::new(url, m))
            }
            Playlist::Master(master) => {
                // 多码率：按策略选一条再拉一次。选中失败直接报错——退回「第一个
                // 变体」看似宽容，实际会把 360p 当 1080p 录下来，事后才发现。
                // 首次选档再叠一层「开播初期等目标档位」（见 [`QualityWait`]）。
                let variant = self.choose_variant(url, master).await?;
                let variant_url = variant.url.clone();
                let text = self.fetch_text(&variant_url).await?;
                let inner = parse_playlist(&text, &variant_url, self.keys.as_deref())
                    .map_err(|e| IngestError::Playlist(e.to_string()))?;
                match inner {
                    Playlist::Media(m) => {
                        self.pin_variant(&variant_url);
                        Ok(FetchedPlaylist::new(variant_url, m))
                    }
                    // master 指向 master：规范允许但本项目不追（MAX_MASTER_DEPTH
                    // 只在解析器内部生效，这里再追下去就是无限循环风险）。
                    Playlist::Master(_) => Err(IngestError::Playlist(
                        "变体清单仍是 master，放弃追踪".to_string(),
                    )),
                }
            }
        }
    }

    /// 在 master 上选档；首次选档且目标档位未发布时按 [`QualityWait`] 等待。
    ///
    /// 等待只在开播第一次选档发生：录制中重选（钉住失败 / 换源）必须立刻给
    /// 结果，否则一轮清单轮询被拖住就是实打实的缺口。
    async fn choose_variant(
        &self,
        master_url: &str,
        master: MasterPlaylist,
    ) -> Result<Variant, IngestError> {
        let mut master = master;
        let mut selected = select_variant(&master, self.variant)
            .cloned()
            .ok_or_else(|| IngestError::Playlist("master 清单没有可用变体".to_string()))?;
        let first = !self.first_selection_done.load(Ordering::Relaxed);
        if !first || !self.quality_wait.is_on() || variant_meets_target(self.variant, &selected) {
            self.first_selection_done.store(true, Ordering::Relaxed);
            return Ok(selected);
        }

        let started = vigilrec_config::clock::mono();
        let deadline = started + Duration::from_millis(self.quality_wait.window_ms);
        tracing::info!(
            target = %self.target_label(),
            available = %variant_label(&selected),
            window_ms = self.quality_wait.window_ms,
            "开播初期等待目标档位"
        );
        loop {
            if vigilrec_config::clock::mono() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(self.quality_wait.poll_ms.max(1))).await;
            match self.refetch_master(master_url).await {
                Ok(Playlist::Master(next)) => {
                    master = next;
                    if let Some(v) = select_variant(&master, self.variant).cloned() {
                        selected = v;
                        if variant_meets_target(self.variant, &selected) {
                            break;
                        }
                    }
                }
                // 清单退化成 media：没有变体可选，按当前选中继续。
                Ok(Playlist::Media(_)) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "档位等待期间重拉 master 失败，继续等待");
                }
            }
        }
        self.first_selection_done.store(true, Ordering::Relaxed);
        let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = if variant_meets_target(self.variant, &selected) {
            tracing::info!(actual = %variant_label(&selected), waited_ms, "目标档位已到位");
            QualityOutcome::TargetMet {
                actual: variant_label(&selected),
            }
        } else {
            let outcome = QualityOutcome::Downgraded {
                target: self.target_label(),
                actual: variant_label(&selected),
                waited_ms,
            };
            tracing::warn!(
                target = %self.target_label(),
                actual = %variant_label(&selected),
                waited_ms,
                "档位等待超时，就近降级"
            );
            outcome
        };
        if let Some(notice) = &self.quality_notice {
            notice(outcome);
        }
        Ok(selected)
    }

    /// 重拉一次 master（档位等待用）。
    async fn refetch_master(&self, url: &str) -> Result<Playlist, IngestError> {
        let text = self.fetch_text(url).await?;
        parse_playlist(&text, url, self.keys.as_deref())
            .map_err(|e| IngestError::Playlist(e.to_string()))
    }

    /// 目标档位标签（只有 `MaxHeight` 有显式目标）。
    fn target_label(&self) -> String {
        match self.variant {
            VariantPolicy::MaxHeight(h) => format!("≤{h}p"),
            VariantPolicy::HighestBitrate => "最高码率".to_string(),
            VariantPolicy::First => "首个变体".to_string(),
        }
    }

    fn pinned_url(&self) -> Option<String> {
        self.pin.lock().as_ref().map(|p| p.url.clone())
    }

    fn pin_variant(&self, url: &str) {
        *self.pin.lock() = Some(VariantPin {
            url: url.to_string(),
            failures: 0,
        });
    }

    fn pin_succeeded(&self) {
        if let Some(p) = self.pin.lock().as_mut() {
            p.failures = 0;
        }
    }

    /// 记一次失败；返回是否已放弃钉住（达到上限）。
    fn pin_failed(&self) -> bool {
        let mut guard = self.pin.lock();
        match guard.as_mut() {
            Some(p) => {
                p.failures = p.failures.saturating_add(1);
                if p.failures >= MAX_PIN_FAILURES {
                    *guard = None;
                    true
                } else {
                    false
                }
            }
            None => true,
        }
    }

    fn clear_pin(&self) {
        *self.pin.lock() = None;
    }
}

/// 首选源失败后的冷却时间：避免每轮清单轮询都先撞一次死源。
const ALTERNATE_COOLDOWN: Duration = Duration::from_secs(10);

#[async_trait]
impl PlaylistSource for HttpPlaylistSource {
    async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
        let current = self.url();
        let mut candidates = vec![current.clone()];
        for alt in &self.alternates {
            if !candidates.iter().any(|u| u == alt) {
                candidates.push(alt.clone());
            }
        }

        let mut last_err: Option<IngestError> = None;
        for url in candidates {
            if url != current {
                let failed = self.failed_sources.lock().get(&url).copied();
                if failed.is_some_and(|at| at.elapsed() < ALTERNATE_COOLDOWN) {
                    continue;
                }
                // 换到备用源时旧钉住的变体地址属于另一个 host，必须作废，
                // 让 fetch_one 按备用源的 master 重新选档。
                self.clear_pin();
            }
            match self.fetch_one(&url).await {
                Ok(playlist) => {
                    self.failed_sources.lock().remove(&url);
                    self.set_url(url);
                    return Ok(playlist);
                }
                Err(err) => {
                    tracing::warn!(url = %short_url(&url), error = %err, "HLS 清单源失败，尝试备用源");
                    self.failed_sources
                        .lock()
                        .insert(url, vigilrec_config::clock::mono());
                    last_err = Some(err);
                }
            }
        }
        Err(last_err
            .unwrap_or_else(|| IngestError::Transport("所有 HLS 清单源都在冷却中".to_string())))
    }

    /// 响应式重拉：CDN 连续失败触发 `RefreshPlaylist` 后由主循环真实调用。
    ///
    /// 重新走网络、重新读 `self.url()` 并重新做 master 变体选择；上游若已通过
    /// [`Self::set_url`] 换址，这里自然拿到新 URL，主循环据此判
    /// `PlaylistSwapped` / `PlaylistSameUrl`。
    async fn refresh(&self) -> Result<FetchedPlaylist, IngestError> {
        tracing::info!(url = %short_url(&self.url()), "CDN 失败后响应式重拉清单");
        self.fetch().await
    }

    async fn re_resolve(&self) -> PlaylistRefresh {
        let Some(resolver) = &self.resolver else {
            return PlaylistRefresh::Unsupported;
        };
        // 注意：**不要在这里提前 `set_url`**。
        // session 层拿到 `Swapped(url)` 后用 `is_new_source_url(&url)` 比较
        // `current_url()` 判断是否真换源；若这里先把基址改成新 url，比较必然
        // 相等 → 每次重解析都被误判成「同一清单 URL，刷新失败」→ 连续 5 次即
        // `PlaylistErrors` 停录（0 分片 0 字节）。落地新址交给判定为换源后
        // 的 `apply_playlist_swap`（它内部才 `set_url`），判定为同址时基址不变、
        // 下一轮 `fetch()` 继续用旧 URL。故此处只解析、不落地。
        resolver.re_resolve().await
    }

    /// 强制完整解析（stall 时用）：跳过平台轻量换址缓存，直接重新 probe。
    async fn re_resolve_fresh(&self) -> PlaylistRefresh {
        let Some(resolver) = &self.resolver else {
            return PlaylistRefresh::Unsupported;
        };
        resolver.re_resolve_fresh().await
    }

    fn set_url(&self, url: &str) -> bool {
        HttpPlaylistSource::set_url(self, url)
    }

    fn current_url(&self) -> Option<String> {
        Some(HttpPlaylistSource::url(self))
    }
}

/// 分片取回器：解析密钥 + 下载 + 解密。
pub struct HttpSegmentFetcher {
    client: Arc<dyn HttpClient>,
    downloader: SegmentDownloader,
    headers: Headers,
    /// 平台专用密钥还原器；`None` 表示 key 响应就是明文。
    ///
    /// 用函数指针而非枚举：枚举会让每加一个加密平台都回本文件加一条 `match`
    /// 分支，通用分片引擎从此认识平台名（见 `vigilrec_sources::KeyDecoder` 注释）。
    key_decoder: Option<KeyDecoder>,
    /// 密钥缓存：key URI → 密钥字节。
    keys: Mutex<HashMap<String, Vec<u8>>>,
    /// init 缓存：init URL → 字节（`OnceCell` 保证并发只下一次）。
    init_cache: Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Vec<u8>>>>>,
    /// 分片并发自适应控制器：决策在此读取并落地到真实下载许可。
    adaptive: Arc<AdaptiveController>,
}

impl HttpSegmentFetcher {
    /// 新建。
    pub fn new(
        client: Arc<dyn HttpClient>,
        headers: Headers,
        key_decoder: Option<KeyDecoder>,
    ) -> Self {
        Self {
            client,
            downloader: SegmentDownloader::new(),
            headers,
            key_decoder,
            keys: Mutex::new(HashMap::new()),
            init_cache: Mutex::new(HashMap::new()),
            adaptive: Arc::new(AdaptiveController::new(DEFAULT_SEGMENT_CONCURRENCY)),
        }
    }

    /// 覆盖下载器（重试次数、超时、验收策略）。
    pub fn with_downloader(mut self, d: SegmentDownloader) -> Self {
        self.downloader = d;
        self
    }

    /// 挂 CDN 竞速器（分片下载优先两阶段竞速 + ECH 腿）。
    pub fn with_racer(mut self, racer: std::sync::Arc<CdnRacer>) -> Self {
        self.downloader = std::mem::take(&mut self.downloader).with_racer(racer);
        self
    }

    /// 用配置值覆盖自适应初始并发与上限（装配层注入真实 `segment_concurrency`）。
    pub fn with_adaptive_concurrency(mut self, config_concurrency: usize) -> Self {
        self.adaptive = Arc::new(AdaptiveController::new(config_concurrency));
        self
    }

    /// 挂共享的自适应控制器（与清单源共用近期失败率/耗时窗口）。
    pub fn with_adaptive_controller(mut self, adaptive: Arc<AdaptiveController>) -> Self {
        self.adaptive = adaptive;
        self
    }

    /// 读取当前自适应分片并发决策。
    pub fn adaptive_concurrency(&self) -> usize {
        self.adaptive.decide()
    }

    /// 自适应控制器的近期窗口统计（诊断用）。
    pub fn adaptive_stats(&self) -> AdaptiveStats {
        self.adaptive.stats()
    }

    /// 已缓存的密钥条数（诊断用）。
    pub fn cached_keys(&self) -> usize {
        self.keys.lock().len()
    }

    /// 清空密钥缓存（换密钥/重连时用）。
    pub fn clear_keys(&self) {
        self.keys.lock().clear();
    }

    /// 取/建一个 init 缓存槽（上限 [`INIT_CACHE_CAP`]）。
    fn init_slot(&self, url: &str) -> Arc<tokio::sync::OnceCell<Vec<u8>>> {
        let mut cache = self.init_cache.lock();
        if let Some(cell) = cache.get(url) {
            return cell.clone();
        }
        if cache.len() >= crate::stopline::INIT_CACHE_CAP {
            // 参考实现同样只保留最近 16 个：init 变更极低频，超出部分是旧世代。
            cache.clear();
        }
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cache.insert(url.to_string(), cell.clone());
        cell
    }

    /// 真正下载一个 init 段。
    ///
    /// 用一份放宽了「小分片」阈值的下载器：init 只有 ~1KB，按媒体分片阈值
    /// 会被误判成残体。其余重试/竞速/超时策略不变。
    async fn load_init(
        &self,
        url: &str,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> Result<Vec<u8>, String> {
        let mut downloader = self.downloader.clone();
        downloader.policy.min_bytes = 1;
        fetch_init_bytes(
            self.client.as_ref(),
            &self.headers,
            &downloader,
            url,
            limiter,
            cancel,
        )
        .await
    }

    /// 取回一个 `#EXT-X-KEY` 声明的密钥。
    ///
    /// 返回 `Ok(None)` 表示该分片不加密。
    async fn resolve_key(&self, spec: &HlsKey) -> Result<Option<SegmentKey>, String> {
        match spec.method {
            KeyMethod::None => return Ok(None),
            KeyMethod::Aes128 => {}
            KeyMethod::SampleAes => {
                // SAMPLE-AES 要按 NAL 边界局部解密，不是整段 CBC，硬解出来是花屏。
                return Err("SAMPLE-AES 暂不支持".to_string());
            }
            KeyMethod::Other(ref m) => return Err(format!("未知加密方法 {m}")),
        }
        let uri = spec
            .uri
            .as_deref()
            .ok_or_else(|| "EXT-X-KEY 缺少 URI".to_string())?;

        let cached = self.keys.lock().get(uri).cloned();
        let raw = match cached {
            Some(k) => k,
            None => {
                // 密钥请求是**瞬时故障**高发点（代理抖动/边缘 5xx/429）。这里若
                // 一次失败就返回 Err，上层会把它当永久错误把该分片永久跳过，
                // 直接丢片。先做短重试；4xx（非 408/429）才是真永久。
                let mut resp = None;
                let mut last_err = String::new();
                for attempt in 0..3u32 {
                    match self.client.get(uri, &self.headers).await {
                        Ok(r) if r.is_success() => {
                            resp = Some(r);
                            break;
                        }
                        Ok(r) if is_retryable_key_status(r.status) => {
                            last_err = format!("取密钥返回 {}", r.status);
                        }
                        Ok(r) => {
                            // 4xx：URI 错/权限不足/密钥已失效，重试无意义。
                            return Err(format!("取密钥返回 {}", r.status));
                        }
                        Err(e) => {
                            last_err = format!("取密钥失败: {e}");
                        }
                    }
                    if attempt + 1 < 3 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 * u64::from(attempt + 1),
                        ))
                        .await;
                    }
                }
                let resp = resp.ok_or(last_err)?;
                let key = match self.key_decoder {
                    None => resp.body,
                    Some(decode) => decode(&resp.body)
                        .ok_or_else(|| "密钥还原失败：平台还原器拒绝这段字节".to_string())?,
                };
                if !matches!(key.len(), 16 | 24 | 32) {
                    return Err(format!("密钥长度非法: {}", key.len()));
                }
                self.keys.lock().insert(uri.to_string(), key.clone());
                key
            }
        };
        let mut out = SegmentKey::new(raw);
        if let Some(iv) = spec.iv {
            out = out.with_iv(iv);
        }
        Ok(Some(out))
    }
}

/// 密钥请求里值得重试的状态码：超时/限流/上游 5xx。
fn is_retryable_key_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

#[async_trait]
impl SegmentFetcher for HttpSegmentFetcher {
    async fn fetch(
        &self,
        job: &DownloadJob,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> SegmentOutcome {
        // 生产调用点：真实分片下载路径读取自适应决策，并用许可闸门落地并发。
        // 许可由本函数持有到下载结束（含解密/落盘），不会被控制器缩容回收。
        let concurrency = self.adaptive.decide();
        let _permit = self.adaptive.acquire().await;
        tracing::trace!(seq = job.seq, concurrency, "自适应分片下载许可");
        let mut req = job.to_request(&self.headers);
        // `job.key` 是已解析的密钥（断点续录/外部注入）；`key_spec` 是清单里的
        // 原始声明，需要现取。两者互斥，前者优先。
        if req.key.is_none() {
            if let Some(spec) = &job.key_spec {
                match self.resolve_key(spec).await {
                    Ok(Some(k)) => req = req.with_key(k),
                    Ok(None) => {}
                    Err(reason) => {
                        // resolve_key 内部已对瞬时故障重试；到这里只剩永久错误
                        //（SAMPLE-AES/未知方法/4xx/密钥长度非法），跳过该分片。
                        return SegmentOutcome::Skipped {
                            reason,
                            attempts: 0,
                            evicted: false,
                        };
                    }
                }
            }
        }
        let started = vigilrec_config::clock::mono();
        let outcome = self
            .downloader
            .download_to_memory(self.client.as_ref(), &req, limiter, cancel, None)
            .await;
        // BIGO 保护头只作用于清单里带标记的分片：下载/解密完成后还原前两个
        // TS 包头。数据不合法时转成 Skipped，绝不把半截掩码数据写进文件。
        let outcome = restore_bigo_protection(outcome, job.bigo_web_protection);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
        // 重试与耗时都是分片级语义源（下载器内部重试次数只有这里看得到），
        // 顺手记进全局账本；Info 级下 segment_duration 会被指标层直接丢弃，
        // 不会给 20 路并发带来原子加热点。
        let metrics = vigilrec_config::metrics::global();
        let attempts = match &outcome {
            SegmentOutcome::Downloaded { attempts, .. }
            | SegmentOutcome::Skipped { attempts, .. } => *attempts,
            SegmentOutcome::Cancelled => 0,
        };
        if attempts > 1 {
            metrics.record_segment_retry();
        }
        metrics.record_segment_duration(duration_ms);
        // 把本次真实下载结果喂进自适应窗口：下次清单拉取/分片下载时，
        // `decide()` 就会按最近失败率与耗时调整并发上限内的目标值。
        //
        // 404（逐出）与 418（边缘未就绪）不是拥塞信号：不计入失败率，
        // 否则源端尚未发布时并发会被错误减半。
        observe_adaptive(&self.adaptive, &outcome, duration_ms);
        outcome
    }

    fn prefetch_init(&self, url: &str) {
        // 与参考实现一致：init 变更点一出现就后台取回，任务真正写盘时通常已就绪。
        // 同一 URL 的并发请求由 `OnceCell` 合并，只真的下一次。
        let cell = self.init_slot(url);
        if cell.get().is_some() {
            return;
        }
        let client = self.client.clone();
        let headers = self.headers.clone();
        let mut downloader = self.downloader.clone();
        downloader.policy.min_bytes = 1;
        let limiter = DownloadRateLimiter::new(0);
        let cancel = CancelFlag::new();
        let url = url.to_string();
        vigilrec_task::TaskSet::process_global().spawn("hls-init-fetch", async move {
            let _ = cell
                .get_or_try_init(|| async {
                    fetch_init_bytes(
                        client.as_ref(),
                        &headers,
                        &downloader,
                        &url,
                        &limiter,
                        &cancel,
                    )
                    .await
                })
                .await;
        });
    }

    async fn fetch_init(
        &self,
        url: &str,
        limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> SegmentOutcome {
        let cell = self.init_slot(url);
        let res = cell
            .get_or_try_init(|| async { self.load_init(url, limiter, cancel).await })
            .await;
        match res {
            Ok(bytes) => SegmentOutcome::Downloaded {
                bytes: bytes.len() as u64,
                attempts: 1,
                data: bytes.clone(),
            },
            Err(reason) => SegmentOutcome::Skipped {
                reason,
                attempts: 1,
                evicted: false,
            },
        }
    }
}

/// 还原 BIGO `#EXT-X-BIGO-WEB-PROTECTION` 分片头。
///
/// 只有 `Downloaded` 且 job 带 seed 时才处理；长度不足 `2 * 188` 或还原后
/// 不是 MPEG-TS（前两包同步字节不是 `0x47`）时返回 `Skipped`，让 session
/// 记 GAP 继续，而不是写出一个无法解码的坏片。
fn restore_bigo_protection(outcome: SegmentOutcome, seed: Option<u32>) -> SegmentOutcome {
    let Some(seed) = seed else {
        return outcome;
    };
    match outcome {
        SegmentOutcome::Downloaded {
            bytes,
            attempts,
            mut data,
        } => {
            if data.len() < 2 * 188 {
                return SegmentOutcome::Skipped {
                    reason: format!(
                        "BIGO 保护头分片过短（{} < {} 字节），无法还原 TS 包头",
                        data.len(),
                        2 * 188
                    ),
                    attempts,
                    evicted: false,
                };
            }
            restore_bigo_web_protection(&mut data, seed);
            if data[0] != 0x47 || data[188] != 0x47 {
                return SegmentOutcome::Skipped {
                    reason: "BIGO 保护头还原后不是 MPEG-TS（同步字节不是 0x47）".to_string(),
                    attempts,
                    evicted: false,
                };
            }
            SegmentOutcome::Downloaded {
                bytes,
                attempts,
                data,
            }
        }
        other => other,
    }
}

/// 把一次分片结果喂给自适应并发控制器。
///
/// 「源未就绪」两类（404 逐出 / 418 teapot）既不记成功也不记失败；
/// 其余结果照旧进入失败率窗口。
fn observe_adaptive(adaptive: &AdaptiveController, outcome: &SegmentOutcome, duration_ms: u64) {
    if !outcome.is_source_not_ready() {
        adaptive.observe(outcome.is_downloaded(), duration_ms);
    }
}

/// 日志用的短 URL：保留 host 与末段，隐去中间路径。
///
/// 分片 URL 常带会话 token（`/live/abc123/seg_42.ts?sig=...`），整条打进日志
/// 等于把签名写进日志文件。
pub fn short_url(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let (scheme, rest) = match no_query.split_once("://") {
        Some((s, r)) => (Some(s), r),
        None => (None, no_query),
    };
    let mut parts = rest.splitn(2, '/');
    let host = parts.next().unwrap_or(rest);
    let tail = parts
        .next()
        .and_then(|p| p.rsplit('/').next())
        .filter(|s| !s.is_empty());
    match (scheme, tail) {
        (Some(s), Some(t)) => format!("{s}://{host}/…/{t}"),
        (Some(s), None) => format!("{s}://{host}"),
        (None, Some(t)) => format!("{host}/…/{t}"),
        (None, None) => host.to_string(),
    }
}

/// 竞速验收清单响应：2xx 之外还要求体以 `#EXTM3U` 开头。
///
/// 有的 CDN 在错误时仍回 200 + HTML 错误页；不挡掉会让竞速选中坏腿，
/// 随后解析报「不是清单」，竞速反而比直连更糟。
fn looks_like_playlist(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vigilrec_net::{ChunkSink, HttpResponse, NetError, StreamHead};

    /// 清单请求头必须带 `no-cache`，且平台注入的同名头被剔除（不出现重复值）。
    #[test]
    fn playlist_headers_force_no_cache_and_dedupe() {
        let src = HttpPlaylistSource::new(
            Arc::new(FakeClient::new()),
            "https://cdn/x.m3u8",
            vec![
                ("Cache-Control".to_string(), "max-age=60".to_string()),
                ("User-Agent".to_string(), "ua".to_string()),
            ],
            VariantPolicy::First,
        );
        let headers = src.playlist_headers();
        let all = |name: &str| -> Vec<&str> {
            headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(
            all("cache-control"),
            vec!["no-cache"],
            "必须覆盖为 no-cache"
        );
        assert_eq!(all("pragma"), vec!["no-cache"]);
        assert_eq!(all("user-agent"), vec!["ua"], "其余平台头原样保留");
    }

    /// 竞速只在首轮或连续失败后才启用；正常轮询必须单腿（稳定同一边缘）。
    #[test]
    fn race_gate_only_opens_on_first_or_after_failures() {
        assert!(should_race(&RaceGate::default()), "首轮允许竞速选路");
        assert!(!should_race(&RaceGate {
            first_done: true,
            failures: 0
        }));
        assert!(!should_race(&RaceGate {
            first_done: true,
            failures: RACE_AFTER_FAILURES - 1
        }));
        assert!(should_race(&RaceGate {
            first_done: true,
            failures: RACE_AFTER_FAILURES
        }));
    }

    /// 固定应答的假客户端。
    #[derive(Default)]
    struct FakeClient {
        routes: BTreeMap<String, (u16, Vec<u8>)>,
        calls: AtomicUsize,
    }

    impl FakeClient {
        fn new() -> Self {
            Self::default()
        }

        fn with(mut self, url: &str, status: u16, body: impl Into<Vec<u8>>) -> Self {
            self.routes.insert(url.to_string(), (status, body.into()));
            self
        }

        fn answer(&self, url: &str) -> (u16, Vec<u8>) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.routes
                .get(url)
                .cloned()
                .unwrap_or((404, b"not found".to_vec()))
        }
    }

    #[async_trait]
    impl HttpClient for FakeClient {
        async fn get(&self, url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            let (status, body) = self.answer(url);
            Ok(HttpResponse {
                status,
                body,
                headers: Vec::new(),
            })
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            Ok(HttpResponse {
                status: 200,
                body: Vec::new(),
                headers: Vec::new(),
            })
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            Ok(200)
        }

        async fn get_stream(
            &self,
            url: &str,
            _headers: &Headers,
            sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            let (status, body) = self.answer(url);
            let head = StreamHead {
                status,
                headers: vec![("content-length".to_string(), body.len().to_string())],
            };
            sink.on_head(&head).await?;
            if status == 200 {
                sink.chunk(&body).await?;
            }
            Ok(head)
        }
    }

    const MEDIA: &str = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXTINF:2.000000,\n\
seg0.m4s\n\
#EXTINF:2.000000,\n\
seg1.m4s\n\
#EXT-X-ENDLIST\n";

    fn master(body: &str) -> String {
        format!("#EXTM3U\n{body}")
    }

    /// 按脚本依次返回 master（超出取最后一个），其它 URL 一律回固定 media。
    ///
    /// 模拟「开播初期 master 只有低档、几秒后高档才挂上来」。
    struct ScriptClient {
        masters: Vec<String>,
        master_hits: AtomicUsize,
    }

    impl ScriptClient {
        fn new(masters: Vec<String>) -> Self {
            Self {
                masters,
                master_hits: AtomicUsize::new(0),
            }
        }

        fn next_master(&self) -> String {
            let idx = self
                .master_hits
                .fetch_add(1, Ordering::Relaxed)
                .min(self.masters.len().saturating_sub(1));
            self.masters.get(idx).cloned().unwrap_or_default()
        }
    }

    #[async_trait]
    impl HttpClient for ScriptClient {
        async fn get(&self, url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            let body = if url.ends_with("master.m3u8") {
                self.next_master()
            } else {
                MEDIA.to_string()
            };
            Ok(HttpResponse {
                status: 200,
                body: body.into_bytes(),
                headers: Vec::new(),
            })
        }

        async fn post(
            &self,
            _url: &str,
            _headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            Ok(HttpResponse {
                status: 200,
                body: Vec::new(),
                headers: Vec::new(),
            })
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            Ok(200)
        }

        async fn get_stream(
            &self,
            url: &str,
            _headers: &Headers,
            sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            let body = if url.ends_with("master.m3u8") {
                self.next_master().into_bytes()
            } else {
                MEDIA.as_bytes().to_vec()
            };
            let head = StreamHead {
                status: 200,
                headers: vec![("content-length".to_string(), body.len().to_string())],
            };
            sink.on_head(&head).await?;
            sink.chunk(&body).await?;
            Ok(head)
        }
    }

    const LOW_ONLY: &str = "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n";
    const LOW_AND_720: &str = "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720\nmid.m3u8\n";

    #[tokio::test]
    async fn media_playlist_is_returned_as_is() {
        let client = Arc::new(FakeClient::new().with("https://cdn/x.m3u8", 200, MEDIA));
        let src =
            HttpPlaylistSource::new(client, "https://cdn/x.m3u8", vec![], VariantPolicy::First);
        let got = src.fetch().await.unwrap();
        assert_eq!(got.playlist.segments.len(), 2);
        assert_eq!(got.url, "https://cdn/x.m3u8");
        assert!(got.playlist.end_list);
    }

    #[tokio::test]
    async fn falls_back_to_alternate_when_primary_fails() {
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/dead.m3u8", 503, "busy")
                .with("https://cdn/live.m3u8", 200, MEDIA),
        );
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/dead.m3u8",
            vec![],
            VariantPolicy::First,
        )
        .with_alternates(vec!["https://cdn/live.m3u8".into()]);
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/live.m3u8");
        assert_eq!(got.playlist.segments.len(), 2);
        assert_eq!(src.url(), "https://cdn/live.m3u8");
    }

    #[tokio::test]
    async fn master_is_resolved_to_selected_variant() {
        let m = master(
            "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhigh.m3u8\n",
        );
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/master.m3u8", 200, m)
                .with("https://cdn/low.m3u8", 200, MEDIA)
                .with("https://cdn/high.m3u8", 200, MEDIA),
        );
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::HighestBitrate,
        );
        let got = src.fetch().await.unwrap();
        // 选最高码率：FetchedPlaylist 的 url 必须指向变体本身，否则下一轮
        // 又会拉 master、又选一次，等于每轮多一次往返。
        assert_eq!(got.url, "https://cdn/high.m3u8");
        assert_eq!(got.playlist.segments.len(), 2);
    }

    #[tokio::test]
    async fn max_height_prefers_nearest_below() {
        let m = master(
            "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhigh.m3u8\n",
        );
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/master.m3u8", 200, m)
                .with("https://cdn/low.m3u8", 200, MEDIA)
                .with("https://cdn/high.m3u8", 200, MEDIA),
        );
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::MaxHeight(720),
        );
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/low.m3u8");
    }

    /// 目标档位判定（纯函数）：只有 `MaxHeight` 有显式目标。
    #[test]
    fn target_variant_predicate_covers_policies() {
        fn variant(resolution: Option<(u32, u32)>) -> Variant {
            Variant {
                url: "https://cdn/v.m3u8".into(),
                bandwidth: 1_000_000,
                average_bandwidth: None,
                resolution,
                codecs: None,
                frame_rate: None,
            }
        }
        assert!(variant_meets_target(
            VariantPolicy::HighestBitrate,
            &variant(Some((640, 360)))
        ));
        assert!(variant_meets_target(
            VariantPolicy::First,
            &variant(Some((640, 360)))
        ));
        assert!(variant_meets_target(
            VariantPolicy::MaxHeight(720),
            &variant(Some((1280, 720)))
        ));
        assert!(!variant_meets_target(
            VariantPolicy::MaxHeight(720),
            &variant(Some((640, 360)))
        ));
        assert!(
            variant_meets_target(VariantPolicy::MaxHeight(720), &variant(None)),
            "无 RESOLUTION 无从判断，按到位处理，不为未知信息白等窗口"
        );
    }

    /// 开播初期目标档位未出现时进等待窗口；下一轮 master 挂上 720p 即选中。
    #[tokio::test]
    async fn quality_wait_picks_target_when_master_catches_up() {
        let client = Arc::new(ScriptClient::new(vec![
            master(LOW_ONLY),
            master(LOW_AND_720),
        ]));
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::MaxHeight(720),
        )
        .with_quality_wait(QualityWait {
            window_ms: 2_000,
            poll_ms: 5,
        });
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/mid.m3u8", "等到 720p 再开录");
    }

    /// 窗口结束仍没有目标档位：就近降级，并回调明确的降级结果（事件数据源）。
    #[tokio::test]
    async fn quality_wait_times_out_and_reports_downgrade() {
        let client = Arc::new(ScriptClient::new(vec![master(LOW_ONLY)]));
        let seen: Arc<Mutex<Vec<QualityOutcome>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::MaxHeight(720),
        )
        .with_quality_wait(QualityWait {
            window_ms: 120,
            poll_ms: 20,
        })
        .with_quality_notice(move |o| sink.lock().push(o));
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/low.m3u8");
        let seen = seen.lock();
        assert_eq!(seen.len(), 1, "降级只回调一次");
        match &seen[0] {
            QualityOutcome::Downgraded {
                target,
                actual,
                waited_ms,
            } => {
                assert_eq!(target, "≤720p");
                assert_eq!(actual, "360p@800k");
                assert!(*waited_ms >= 100, "必须真的等过窗口: {waited_ms}");
            }
            other => panic!("应为降级: {other:?}"),
        }
    }

    /// `window_ms = 0` 关闭等待：一轮就选档开录，不多拉 master。
    #[tokio::test]
    async fn quality_wait_off_never_refetches_master() {
        let client = Arc::new(ScriptClient::new(vec![
            master(LOW_ONLY),
            master(LOW_AND_720),
        ]));
        let src = HttpPlaylistSource::new(
            client.clone(),
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::MaxHeight(720),
        )
        .with_quality_wait(QualityWait::OFF);
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/low.m3u8");
        assert_eq!(client.master_hits.load(Ordering::Relaxed), 1);
    }

    /// 等待只作用于首次选档：录制中重选（钉住失败）不再等待，避免拖出缺口。
    #[tokio::test]
    async fn quality_wait_only_applies_to_first_selection() {
        let client = Arc::new(ScriptClient::new(vec![master(LOW_ONLY)]));
        let src = HttpPlaylistSource::new(
            client.clone(),
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::MaxHeight(720),
        )
        .with_quality_wait(QualityWait {
            window_ms: 200,
            poll_ms: 50,
        });
        let _ = src.fetch().await.unwrap();
        let before = client.master_hits.load(Ordering::Relaxed);
        assert!(before > 1, "首次选档必须真的重拉过 master: {before}");
        src.clear_pin();
        let got = src.fetch().await.unwrap();
        assert_eq!(got.url, "https://cdn/low.m3u8");
        assert_eq!(
            client.master_hits.load(Ordering::Relaxed),
            before + 1,
            "录制中重选不再等待"
        );
    }

    #[tokio::test]
    async fn http_error_is_transport_error() {
        let client = Arc::new(FakeClient::new().with("https://cdn/x.m3u8", 403, "no"));
        let src =
            HttpPlaylistSource::new(client, "https://cdn/x.m3u8", vec![], VariantPolicy::First);
        let err = src.fetch().await.unwrap_err();
        assert!(err.demotes_source(), "403 必须降级换源: {err:?}");
        assert!(!err.is_normal_end());
    }

    #[tokio::test]
    async fn bad_playlist_is_playlist_error() {
        let client = Arc::new(FakeClient::new().with(
            "https://cdn/x.m3u8",
            200,
            "<html><body>error</body></html>",
        ));
        let src =
            HttpPlaylistSource::new(client, "https://cdn/x.m3u8", vec![], VariantPolicy::First);
        let err = src.fetch().await.unwrap_err();
        assert!(matches!(err, IngestError::Playlist(_)), "{err:?}");
    }

    #[tokio::test]
    async fn oversized_playlist_is_rejected() {
        let big = vec![b'#'; MAX_PLAYLIST_BYTES + 1];
        let client = Arc::new(FakeClient::new().with("https://cdn/x.m3u8", 200, big));
        let src =
            HttpPlaylistSource::new(client, "https://cdn/x.m3u8", vec![], VariantPolicy::First);
        let err = src.fetch().await.unwrap_err();
        assert!(matches!(err, IngestError::Playlist(_)), "{err:?}");
    }

    #[tokio::test]
    async fn empty_master_without_variants_errors() {
        let client = Arc::new(FakeClient::new().with(
            "https://cdn/master.m3u8",
            200,
            master("#EXT-X-INDEPENDENT-SEGMENTS\n"),
        ));
        let src = HttpPlaylistSource::new(
            client,
            "https://cdn/master.m3u8",
            vec![],
            VariantPolicy::HighestBitrate,
        );
        // 无变体的 master 会被解析器当 media（无 EXTINF 也没有 STREAM-INF）→
        // 得到空分片清单，由 session 判「连续空轮」下播，而不是这里报错。
        let got = src.fetch().await.unwrap();
        assert!(got.playlist.segments.is_empty());
    }

    #[tokio::test]
    async fn set_url_takes_effect_next_round() {
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/a.m3u8", 200, MEDIA)
                .with("https://cdn/b.m3u8", 200, MEDIA),
        );
        let src =
            HttpPlaylistSource::new(client, "https://cdn/a.m3u8", vec![], VariantPolicy::First);
        assert_eq!(src.url(), "https://cdn/a.m3u8");
        assert!(src.set_url("https://cdn/b.m3u8"));
        assert!(!src.set_url("https://cdn/b.m3u8"));
        assert_eq!(src.fetch().await.unwrap().url, "https://cdn/b.m3u8");
    }

    #[tokio::test]
    async fn standard_key_is_fetched_once_and_cached() {
        let key = vec![7u8; 16];
        let client = Arc::new(FakeClient::new().with("https://cdn/k.bin", 200, key.clone()));
        let f = HttpSegmentFetcher::new(client.clone(), vec![], None);
        let spec = HlsKey {
            method: KeyMethod::Aes128,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: None,
            key_format: None,
        };
        let got = f.resolve_key(&spec).await.unwrap().unwrap();
        assert_eq!(got.key, key);
        assert!(got.iv.is_none());
        // 第二次必须命中缓存：上千分片共用一个 key URI。
        let again = f.resolve_key(&spec).await.unwrap().unwrap();
        assert_eq!(again.key, key);
        assert_eq!(client.calls.load(Ordering::Relaxed), 1);
        assert_eq!(f.cached_keys(), 1);
    }

    #[tokio::test]
    async fn key_spec_iv_is_carried_over() {
        let client = Arc::new(FakeClient::new().with("https://cdn/k.bin", 200, vec![1u8; 16]));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let spec = HlsKey {
            method: KeyMethod::Aes128,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: Some([9u8; 16]),
            key_format: None,
        };
        assert_eq!(
            f.resolve_key(&spec).await.unwrap().unwrap().iv,
            Some([9u8; 16])
        );
    }

    #[tokio::test]
    async fn unsupported_methods_are_rejected() {
        let client = Arc::new(FakeClient::new());
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let sample = HlsKey {
            method: KeyMethod::SampleAes,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: None,
            key_format: None,
        };
        assert!(f.resolve_key(&sample).await.is_err());
        let other = HlsKey {
            method: KeyMethod::Other("SAMPLE-AES-CTR".to_string()),
            uri: None,
            iv: None,
            key_format: None,
        };
        assert!(f.resolve_key(&other).await.is_err());
        let plain = HlsKey {
            method: KeyMethod::None,
            uri: None,
            iv: None,
            key_format: None,
        };
        assert!(f.resolve_key(&plain).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn missing_uri_and_bad_length_are_rejected() {
        let client = Arc::new(FakeClient::new().with("https://cdn/k.bin", 200, vec![0u8; 10]));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let no_uri = HlsKey {
            method: KeyMethod::Aes128,
            uri: None,
            iv: None,
            key_format: None,
        };
        assert!(f.resolve_key(&no_uri).await.unwrap_err().contains("URI"));
        let bad_len = HlsKey {
            method: KeyMethod::Aes128,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: None,
            key_format: None,
        };
        assert!(f
            .resolve_key(&bad_len)
            .await
            .unwrap_err()
            .contains("长度非法"));
    }

    #[tokio::test]
    async fn garbage_payload_is_reported_not_used_as_key() {
        // 不还原就直接当 key 用会「录出全花屏」，必须报错。
        let client =
            Arc::new(FakeClient::new().with("https://cdn/k.bin", 200, b"garbage".to_vec()));
        let f = HttpSegmentFetcher::new(
            client,
            vec![],
            Some(vigilrec_sources::adapters::baoyu_crypto::decrypt_key_payload),
        );
        let spec = HlsKey {
            method: KeyMethod::Aes128,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: None,
            key_format: None,
        };
        assert!(f.resolve_key(&spec).await.unwrap_err().contains("还原"));
    }

    #[tokio::test]
    async fn key_failure_skips_the_segment_without_retry() {
        let client = Arc::new(FakeClient::new().with("https://cdn/k.bin", 403, "no"));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let mut job = DownloadJob::new(3, "https://cdn/seg3.m4s", 2000);
        job.key_spec = Some(HlsKey {
            method: KeyMethod::Aes128,
            uri: Some("https://cdn/k.bin".to_string()),
            iv: None,
            key_format: None,
        });
        let out = f
            .fetch(&job, &DownloadRateLimiter::new(0), &CancelFlag::new())
            .await;
        match out {
            SegmentOutcome::Skipped {
                reason,
                attempts,
                evicted,
            } => {
                assert!(reason.contains("密钥"), "{reason}");
                assert_eq!(attempts, 0);
                assert!(!evicted);
            }
            other => panic!("应永久跳过: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_segment_is_downloaded_and_decrypted() {
        // 明文分片：走完整 downloader 路径，验证 fetcher 没把 key 逻辑带错。
        let payload = vec![0xABu8; 1024];
        let client = Arc::new(FakeClient::new().with("https://cdn/seg0.m4s", 200, payload.clone()));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let job = DownloadJob::new(0, "https://cdn/seg0.m4s", 2000);
        let out = f
            .fetch(&job, &DownloadRateLimiter::new(0), &CancelFlag::new())
            .await;
        match out {
            SegmentOutcome::Downloaded { data, .. } => assert_eq!(data, payload),
            other => panic!("应下载成功: {other:?}"),
        }
    }

    #[test]
    fn short_url_hides_middle_path_and_query() {
        assert_eq!(
            short_url("https://cdn.example.com/live/abc123/seg_42.ts?sig=deadbeef"),
            "https://cdn.example.com/…/seg_42.ts"
        );
        assert_eq!(
            short_url("https://cdn.example.com"),
            "https://cdn.example.com"
        );
        assert_eq!(
            short_url("https://cdn.example.com/"),
            "https://cdn.example.com"
        );
        assert!(!short_url("https://cdn.example.com/a/b/c.ts?token=secret").contains("secret"));
    }

    #[test]
    fn adaptive_concurrency_reacts_to_failures_and_latency() {
        // 失败率过线 → 乘性减；配置值始终是上限。
        assert_eq!(
            adaptive_concurrency(
                4,
                4,
                AdaptiveStats {
                    failure_rate: 0.5,
                    avg_duration_ms: 100.0
                }
            ),
            2
        );
        // 没失败但明显变慢 → 温和减 1（允许恢复到配置上限 6）。
        assert_eq!(
            adaptive_concurrency(
                4,
                6,
                AdaptiveStats {
                    failure_rate: 0.0,
                    avg_duration_ms: 2_000.0
                }
            ),
            3
        );
        // 快且稳 → 加性增 1，但绝不越过配置上限。
        let fast = AdaptiveStats {
            failure_rate: 0.0,
            avg_duration_ms: 300.0,
        };
        assert_eq!(adaptive_concurrency(2, 4, fast), 3);
        assert_eq!(adaptive_concurrency(4, 4, fast), 4);
        // 冷启动无样本 → 保持配置初始值。
        assert_eq!(
            adaptive_concurrency(
                4,
                4,
                AdaptiveStats {
                    failure_rate: 0.0,
                    avg_duration_ms: 0.0
                }
            ),
            4
        );
    }

    #[test]
    fn network_pressure_caps_concurrency_without_recovery_burst() {
        use vigilrec_net::NetworkPressure;

        // 代理已吃紧：即使分片侧还没样本、AIMD 想保持 8，也只许开 6（3/4）。
        let c = AdaptiveController::new(8);
        assert_eq!(c.max(), 8);
        assert_eq!(c.decide_with(NetworkPressure::Degraded), 6);
        assert_eq!(c.available(), 6);

        // 代理崩：在 6 的基础上继续减半 → 3。
        assert_eq!(c.decide_with(NetworkPressure::Stressed), 3);

        // 压力解除不会一次弹回 8：仍按 AIMD，冷启动无样本保持当前值。
        assert_eq!(c.decide_with(NetworkPressure::Normal), 3);

        // 压到最小时不低于 1。
        let one = AdaptiveController::new(1);
        assert_eq!(one.decide_with(NetworkPressure::Stressed), 1);
    }

    #[tokio::test]
    async fn real_downloads_feed_adaptive_concurrency() {
        // 走真实 SegmentFetcher::fetch 生产路径：成功/拥塞失败都被自适应控制器观察，
        // 50% 失败率必须把并发压到配置初始值以下。
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/ok.m4s", 200, vec![0xABu8; 2048])
                .with("https://cdn/bad.m4s", 503, Vec::new()),
        );
        let f = HttpSegmentFetcher::new(client, vec![], None)
            .with_adaptive_concurrency(DEFAULT_SEGMENT_CONCURRENCY);
        assert_eq!(f.adaptive_concurrency(), DEFAULT_SEGMENT_CONCURRENCY);
        let limiter = DownloadRateLimiter::new(0);
        let cancel = CancelFlag::new();
        for i in 0..8 {
            let url = if i % 2 == 0 {
                "https://cdn/ok.m4s"
            } else {
                "https://cdn/bad.m4s"
            };
            let job = DownloadJob::new(i, url, 2000);
            let _ = f.fetch(&job, &limiter, &cancel).await;
        }
        let stats = f.adaptive_stats();
        assert!(
            stats.failure_rate >= 0.3,
            "50% 失败请求必须让近期失败率越过收缩阈值，实得 {stats:?}"
        );
        assert!(
            f.adaptive_concurrency() < DEFAULT_SEGMENT_CONCURRENCY,
            "近期失败率 50% 时必须收缩并发"
        );
    }

    #[tokio::test]
    async fn source_not_ready_does_not_shrink_adaptive_concurrency() {
        // 404 逐出是「源没发布」，不是链路拥塞：不能把并发减半。
        // 对齐 refs/screc 对 418/404 的「未就绪」语义。
        let client = Arc::new(
            FakeClient::new()
                .with("https://cdn/ok.m4s", 200, vec![0xABu8; 2048])
                .with("https://cdn/gone.m4s", 404, Vec::new()),
        );
        let f = HttpSegmentFetcher::new(client, vec![], None)
            .with_adaptive_concurrency(DEFAULT_SEGMENT_CONCURRENCY);
        let limiter = DownloadRateLimiter::new(0);
        let cancel = CancelFlag::new();
        for i in 0..8 {
            let url = if i % 2 == 0 {
                "https://cdn/ok.m4s"
            } else {
                "https://cdn/gone.m4s"
            };
            let _ = f
                .fetch(&DownloadJob::new(i, url, 2000), &limiter, &cancel)
                .await;
        }
        assert_eq!(
            f.adaptive_stats().failure_rate,
            0.0,
            "404 不应进入自适应失败率窗口"
        );
        assert_eq!(
            f.adaptive_concurrency(),
            DEFAULT_SEGMENT_CONCURRENCY,
            "源未就绪时并发不能收缩"
        );
    }

    /// 构造一段 1024 字节的明文 TS 与对应的 BIGO 保护态字节。
    ///
    /// 用 `restore` 的 XOR 自反性生成：对明文再跑一次还原即得到线上保护态；
    /// 算法本身的正确性由 `vigilrec-media` 的固定向量测试钉住。
    fn protected_segment(seed: u32) -> (Vec<u8>, Vec<u8>) {
        let mut plain = vec![0xABu8; 1024];
        plain[0] = 0x47;
        plain[188] = 0x47;
        let mut wire = plain.clone();
        restore_bigo_web_protection(&mut wire, seed);
        (plain, wire)
    }

    #[tokio::test]
    async fn bigo_protected_segment_is_restored_before_return() {
        let seed = 123_456u32;
        let (plain, wire) = protected_segment(seed);
        assert_ne!(plain, wire, "保护态必须与明文不同");
        let client = Arc::new(FakeClient::new().with("https://cdn/seg0.ts", 200, wire));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let mut job = DownloadJob::new(0, "https://cdn/seg0.ts", 2000);
        job.bigo_web_protection = Some(seed);
        let out = f
            .fetch(&job, &DownloadRateLimiter::new(0), &CancelFlag::new())
            .await;
        match out {
            SegmentOutcome::Downloaded { data, .. } => {
                assert_eq!(data, plain, "前两个 TS 包头必须还原");
            }
            other => panic!("应下载并还原成功: {other:?}"),
        }
    }

    #[tokio::test]
    async fn bigo_short_segment_is_skipped_not_written() {
        // 放宽 min_bytes 才能把 <376 字节的响应送到保护头校验这一层。
        let mut downloader = SegmentDownloader::new();
        downloader.policy.min_bytes = 1;
        let client = Arc::new(FakeClient::new().with("https://cdn/short.ts", 200, vec![0u8; 100]));
        let f = HttpSegmentFetcher::new(client, vec![], None).with_downloader(downloader);
        let mut job = DownloadJob::new(0, "https://cdn/short.ts", 2000);
        job.bigo_web_protection = Some(1);
        let out = f
            .fetch(&job, &DownloadRateLimiter::new(0), &CancelFlag::new())
            .await;
        match out {
            SegmentOutcome::Skipped {
                reason, attempts, ..
            } => {
                assert!(reason.contains("过短"), "{reason}");
                assert_eq!(attempts, 1);
            }
            other => panic!("过短分片必须跳过: {other:?}"),
        }
    }

    #[tokio::test]
    async fn bigo_restored_non_ts_segment_is_skipped() {
        let client = Arc::new(FakeClient::new().with("https://cdn/bad.ts", 200, vec![0u8; 1024]));
        let f = HttpSegmentFetcher::new(client, vec![], None);
        let mut job = DownloadJob::new(0, "https://cdn/bad.ts", 2000);
        job.bigo_web_protection = Some(1);
        let out = f
            .fetch(&job, &DownloadRateLimiter::new(0), &CancelFlag::new())
            .await;
        match out {
            SegmentOutcome::Skipped { reason, .. } => {
                assert!(reason.contains("MPEG-TS"), "{reason}");
            }
            other => panic!("非 TS 分片必须跳过: {other:?}"),
        }
    }
}
