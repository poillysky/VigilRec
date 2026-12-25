//! 封面图缓存（`/api/cover`）。
//!
//! # 为什么要有这一层
//!
//! 各平台的封面（鲍鱼子平台 logo、房间头像、Stripchat 缩略图）是**外站 URL**：
//!
//! 1. **会失效**。实测鲍鱼 9 个子平台里 7 个的封面已经 404（域名换了目录结构），
//!    但 `GET /api/platforms/baoyu/platforms` 每次照样把 9 条 URL 发下来，前端
//!    每次打开弹窗都重新打一遍外站、重新 404 一遍。
//! 2. **会拖慢首屏**。封面是列表里最慢的资源，外站 CDN 在国内经常几百毫秒起步，
//!    直接 `<img src="外站">` 会让「子平台列表」等图片才敢渲染。
//! 3. **会漏隐私**。直接引用外站 URL 意味着每次渲染都把用户 IP 与 Referer
//!    送给那个域名；`<img referrerpolicy="no-referrer">` 只挡 Referer。
//!
//! 所以统一改成：`<img src="/api/cover?u=<原 URL>">`，由后端取一次、落盘、之后
//! 直接读盘。前端从此不直连任何外站图片域名。
//!
//! # 为什么缓存键是 URL 的 sha256
//!
//! 用 URL 原文当文件名会撞上路径分隔符、`?`、超长 query（部分 CDN 的缩略图 URL
//! 带 300+ 字符签名）。sha256 是定长 64 位十六进制，天然是合法文件名，也不需要
//! 转义表。**同一 URL 恒得同一键**，这就是「后面可以直接复用」的实现。
//!
//! # 存什么、不存什么
//!
//! - 只存 `image/*`（按 `Content-Type` 判，也按魔数兜底一次）。
//! - 单张上限 [`MAX_BYTES`]（5 MiB）。封面是缩略图，超过这个尺寸的一律不是封面，
//!   缓存它只会把磁盘吃光。
//! - **失败也缓存**（负缓存）。外站 404 是最常见的情况（鲍鱼 7/9），不记负结果
//!   就等于每次渲染都重打一遍 404。负缓存只记状态码 + 到期时刻，不落空文件。
//!
//! # 为什么不走 `data/cache` 那套
//!
//! `cache_api` 的 `CACHE_FILES` 是**可再生的模型/样本**，`POST /api/cache/clear`
//! 会全删。封面缓存删了也不会重算——它只是「下次再取一遍」，语义不同，所以单独
//! 一个目录 `data/state/covers/`，清缓存不动它（另给 `DELETE /api/cover` 手动清）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use vigilrec_sources::adapters::baoyu::BaoyuRoom;

use crate::app::AppState;
use crate::error::{codes, ApiError, ApiResult};

/// 单张封面上限：5 MiB。
///
/// 封面是列表缩略图，正常在 10–300 KiB。设上限是为了挡住「URL 指向一个视频
/// 或整页 HTML」的情况——没有上限时一次误引用就能把磁盘写满。
const MAX_BYTES: usize = 5 * 1024 * 1024;

/// 取图超时。
///
/// 比平台探测（5s）宽：封面要走代理链，Stripchat/doppiocdn 的缩略图在代理
/// 绕行时 4s 经常不够（实测大量 4s 超时 → 整屏 1x1 占位），放宽到 8s。
/// 封面是异步 `img`，慢一点不影响页面渲染，取不到才影响观感。
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);

/// 封面重定向最大跳数（手动逐跳校验 SSRF，不交给客户端自动跟随）。
const MAX_COVER_REDIRECTS: usize = 5;

/// 静态封面/头像的正缓存有效期（30 天）。
///
/// 头像、子平台 logo、主播资料图这类 URL 基本不变（变也是换新 URL），命中后可以
/// 长期复用。30 天只是给「CDN 换图但没换 URL」这种不规范情况留个出口。
const POSITIVE_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

/// 实时快照类封面的正缓存有效期（30 分钟）。
///
/// Stripchat 的 doppiocdn `/thumbs/<ts>/`、`/previews/` 与 FC2 的
/// `live-storage.fc2.com/thumb/` 都是**直播帧快照**，内容分钟级就变。键已经按
/// 600s 分桶，这里再把复用时长压到 30 分钟：既保证列表秒开（同一桶内有缓存），
/// 又不会长期展示旧画面，也避免历史快照把磁盘撑大。
const SNAPSHOT_TTL: Duration = Duration::from_secs(30 * 60);

/// 负缓存有效期。
///
/// 外站 404 通常是**永久性**的（目录结构变了），但偶尔是临时故障。10 分钟足够
/// 挡住「反复打开弹窗」的重复请求，又不会让一次抖动把图钉死一整天。
const NEGATIVE_TTL: Duration = Duration::from_secs(10 * 60);

/// 网络类失败的负缓存有效期（15 秒）。
///
/// 超时/连不上与「上游 404」性质不同：前者往往是代理抖动或出口瞬断，
/// 用 10 分钟会把一张本来能取到的图钉死成空白。15 秒足够挡住同一屏
/// 几十个 `<img>` 的并发重试，又让前端 `_r` 重试/下次刷新能很快看到真图。
const NETWORK_FAIL_TTL: Duration = Duration::from_secs(15);

/// 缓存目录名（相对 `data/state/`）。
const CACHE_SUBDIR: &str = "covers";

/// 封面缓存磁盘上限（1 GiB）。
///
/// 封面是消耗品：Stripchat 的快照 URL 每 10 分钟一个新桶（见 [`bucket_thumbs`]），
/// 长期运行会持续积累（实测 7k 张 / 458MB），不设上限迟早把数据盘吃满。
const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

/// 淘汰目标水位：超限后删到上限的 80%，避免「写一张触发一次清理」的抖动。
const EVICT_TARGET_BYTES: u64 = MAX_CACHE_BYTES / 5 * 4;

/// 实时快照类封面的独立磁盘上限（256 MiB）。
///
/// Stripchat / FC2 的快照 URL 每 10 分钟分桶换新，若不单独限额会持续制造新
/// blob 并挤掉长期静态封面。单独给快照设 256 MiB 上限，并主动清掉超过
/// [`SNAPSHOT_TTL`] 的过期快照文件（过期后本来也不再被读取）。
const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
/// 快照超限后的淘汰目标水位（上限的 80%）。
const SNAPSHOT_EVICT_TARGET_BYTES: u64 = MAX_SNAPSHOT_BYTES / 5 * 4;
/// 快照过期清理的最小间隔：避免每写一张快照就扫描一次封面目录。
const SNAPSHOT_SWEEP_INTERVAL_MS: i64 = 5 * 60 * 1000;
/// 快照标记文件后缀：`<key>.snap` 存在表示该 blob 属实时快照档。
const SNAP_SUFFIX: &str = "snap";

/// 已知磁盘占用（首次写入时扫描一次，之后按写入累加）。
static COVER_DISK_BYTES: AtomicU64 = AtomicU64::new(0);
/// 已知实时快照占用（单独限额，不与静态封面混算）。
static COVER_SNAPSHOT_BYTES: AtomicU64 = AtomicU64::new(0);
/// 是否已扫描过目录（懒执行：启动路径不扫几千个文件）。
static COVER_DIR_SCANNED: AtomicBool = AtomicBool::new(false);
/// 淘汰任务是否在飞（防并发重复清理）。
static COVER_EVICTING: AtomicBool = AtomicBool::new(false);
/// 上次快照过期清理时刻（ms），用于限频。
static LAST_SNAPSHOT_SWEEP_MS: AtomicU64 = AtomicU64::new(0);

/// 多彩私有封面伪 URL 前缀：`duocai-img://<size><f20>`。
///
/// 多彩 f20 是 `/u/.../*.jpg` 这种私有图片通道路径，由 `kiwi::cover` 直连
/// `36.158.250.17:7955` 取图 + Rabbit 解密（零 App）。适配器把它包成这个伪 URL，
/// 前端照常走 `/api/cover?u=...`，后端本地识别，不再打任何外站。
const DUOCAI_IMG_PREFIX: &str = "duocai-img://";

/// 解析多彩封面伪 URL → `(size, f20 路径)`。
fn parse_duocai_img(url: &str) -> Option<(u16, String)> {
    let rest = url.trim().strip_prefix(DUOCAI_IMG_PREFIX)?;
    let (size, path) = rest.split_once('/')?;
    let size = size.parse::<u16>().ok()?;
    if path.is_empty() {
        return None;
    }
    Some((size, format!("/{path}")))
}

/// 取一张多彩封面：阻塞 TCP + 解密放到 `spawn_blocking`，避免卡住 async 运行时。
async fn fetch_duocai_cover(url: &str) -> Result<Vec<u8>, String> {
    let (size, path) = parse_duocai_img(url).ok_or_else(|| "非多彩封面地址".to_string())?;
    tokio::task::spawn_blocking(move || {
        vigilrec_sources::kiwi::cover::fetch_cover(&path, size, Duration::from_secs(6))
    })
    .await
    .map_err(|e| format!("多彩封面任务失败: {e}"))?
    .map(|(_ext, bytes)| bytes)
    .map_err(|e| e.to_string())
}

/// 名字索引文件名（相对 `data/state/`）。
const NAME_INDEX_FILE: &str = "cover_index.json";

/// 名字索引的一条：某个归一化主播名最近一次见到的封面。
///
/// 只记「名字 → 封面原 URL + 来源平台」，**不记图片本体**：图片按 URL 的
/// `sha256` 落在 `covers/`，同一个 URL 天然命中同一张图，与名字无关。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NameEntry {
    /// 封面原 URL（外站地址；取图仍走 `sha256` 键命中 `covers/`）。
    cover: String,
    /// 来源平台（用于取图时判断走不走代理，如 `baoyu` / `duocai`）。
    platform: String,
    /// 写入时刻（ms），仅作诊断/覆盖判定，不参与过期。
    at_ms: i64,
}

/// 归一化主播名，仅用于跨平台匹配。
///
/// 规则（对齐 `docs/02` §4.1.1）：全角转半角、去 emoji/标点/控制符/零宽/
/// 空白、ASCII 小写，只保留 Unicode 字母数字（含 CJK/谚文）。数学字母等
/// 装饰体属「字母数字」，原样保留。
///
/// 为什么手写而不引 `unicode-normalization`：全仓库无该依赖，为一个匹配
/// 键引入 NFKC 整包不划算；这里要的只是「全角折半角 + 过滤噪声字符」，
/// 用 `char::is_alphanumeric()` 一步到位过滤掉标点/空白/emoji/控制符。
fn normalize_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        // 全角 ASCII（U+FF01..=U+FF5E）→ 半角；全角空格 → 普通空格。
        let c = if ('\u{FF01}'..='\u{FF5E}').contains(&ch) {
            char::from_u32(u32::from(ch) - 0xFEE0).unwrap_or(ch)
        } else if ch == '\u{3000}' {
            ' '
        } else {
            ch
        };
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// 名字索引：归一化主播名 → {平台 → 该平台最近一次见到的封面}。
///
/// 两个来源各占一格（`duocai` 的 `duocai-img://`、`baoyu` 的外站 URL），同名主播
/// 的封面因此互为备份：某一边的图取不到或没缓存时，直接用另一边已缓存的图。
type NameMap = HashMap<String, HashMap<String, NameEntry>>;

/// 在当前时刻（ms）把一条 `名字 → 封面` 写进索引；返回是否新增/变化。
///
/// 按平台分格存：同名主播在多彩与鲍鱼各有一条，互不覆盖（否则后打开的列
/// 表会把另一边的封面冲掉）。相同 `(cover, platform)` 不重复写，返回 `false`
/// ——房间列表每次刷新都会带回全量，不判等会让索引文件每次都重写一遍。
fn insert_name_locked(
    map: &mut NameMap,
    raw_name: &str,
    cover: &str,
    platform: &str,
    now_ms: i64,
) -> bool {
    let name = raw_name.trim();
    let cover = cover.trim();
    if name.is_empty() || cover.is_empty() {
        return false;
    }
    let key = normalize_name(name);
    if key.is_empty() {
        return false;
    }
    let slot = map.entry(key).or_default();
    match slot.get(platform) {
        Some(prev) if prev.cover == cover => false,
        _ => {
            slot.insert(
                platform.to_string(),
                NameEntry {
                    cover: cover.to_string(),
                    platform: platform.to_string(),
                    at_ms: now_ms,
                },
            );
            true
        }
    }
}

/// 当前 Unix 毫秒时间戳（日志/诊断用，不参与 TTL 判定）。
fn now_ms() -> i64 {
    vigilrec_config::clock::wall_ms()
}

/// 内存索引的一条。
#[derive(Debug, Clone)]
enum Entry {
    /// 正缓存：磁盘上有文件，记 MIME 与到期时刻。
    Hit {
        mime: String,
        bytes: u64,
        expires: Instant,
    },
    /// 负缓存：上游明确失败过，记原因与到期时刻。
    Miss { reason: String, expires: Instant },
}

/// 封面缓存的内存索引。
///
/// **只做索引，图片本体在磁盘**。全量图片进内存会让一个几千房间的部署白占几十
/// MiB；索引一条不到 100 字节，十万条也就 10 MiB。
#[derive(Debug, Default)]
pub struct CoverCache {
    entries: Mutex<HashMap<String, Entry>>,
    /// 名字索引：归一化主播名 → {平台 → 封面}。与 `entries`（URL 键）各管一维。
    names: Mutex<NameMap>,
}

impl CoverCache {
    /// 新建空索引。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前索引条数（正 + 负）。
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    /// 索引里记录的正缓存总字节数。
    ///
    /// 与磁盘实际占用分开报：文件被外部删掉时两者会不一致，`/api/cover/stat`
    /// 同时给两个数字，看到差值就知道「索引说缓存了但盘上没了」。
    pub fn bytes(&self) -> u64 {
        self.entries
            .lock()
            .values()
            .map(|e| match e {
                Entry::Hit { bytes, .. } => *bytes,
                Entry::Miss { .. } => 0,
            })
            .sum()
    }

    /// 清空索引（磁盘文件由调用方一并删）。
    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    // ---------------------------------------------------- 名字索引
    //
    // 与 URL 维度的 `entries` 完全独立：`entries` 决定「这张图要不要再下载」，
    // `names` 决定「这个主播的封面 URL 是哪张」。多彩自带 `duocai-img://` 封面，
    // 索引只服务「只有主播名、没有封面 URL」的兜底（如鲍鱼列表打开时回填）。

    /// 按归一化名取候选封面：`prefer` 平台排最前，另一个平台作为同名兜底。
    fn name_entries(&self, norm: &str, prefer: Option<&str>) -> Vec<NameEntry> {
        let map = self.names.lock();
        let Some(slot) = map.get(norm) else {
            return Vec::new();
        };
        let mut out: Vec<NameEntry> = slot.values().cloned().collect();
        out.sort_by_key(|e| {
            (
                prefer.is_some_and(|p| e.platform != p),
                std::cmp::Reverse(e.at_ms),
            )
        });
        out
    }

    /// 名字索引条数。
    pub fn name_len(&self) -> usize {
        self.names.lock().len()
    }

    /// 清空名字索引（磁盘文件由调用方一并删）。
    pub fn name_clear(&self) {
        self.names.lock().clear();
    }

    /// 把一批房间（`name` + `cover`）写进名字索引；返回新增/变化的条数。
    ///
    /// 房间列表拉取后顺手调用，实现「边浏览边建索引」的自动捕获。
    pub fn capture_rooms(&self, rooms: &[BaoyuRoom], platform: &str) -> usize {
        let now = now_ms();
        let mut map = self.names.lock();
        let mut changed = 0usize;
        for r in rooms {
            if insert_name_locked(&mut map, &r.name, &r.cover, platform, now) {
                changed += 1;
            }
        }
        changed
    }

    /// 把统一候选卡片里的「主播名 → 封面」写进名字索引（按候选自身平台归档）。
    pub fn capture_candidates(
        &self,
        rooms: &[vigilrec_sources::add_model::CandidateRoom],
    ) -> usize {
        let now = now_ms();
        let mut map = self.names.lock();
        let mut changed = 0usize;
        for r in rooms {
            let Some(cover) = r.cover.as_deref() else {
                continue;
            };
            if insert_name_locked(&mut map, &r.name, cover, &r.platform, now) {
                changed += 1;
            }
        }
        changed
    }

    /// 把一条房间记录（当前主播名 + 历史别名）写进名字索引；返回新增/变化条数。
    ///
    /// rebuild 时扫 redb `rooms` 用：一个房间可能有多个历史名，全部指向同一封面。
    pub fn capture_room_record(
        &self,
        host_name: &str,
        aliases: &[String],
        cover: &str,
        platform: &str,
    ) -> usize {
        let now = now_ms();
        let mut map = self.names.lock();
        let mut changed = 0usize;
        if insert_name_locked(&mut map, host_name, cover, platform, now) {
            changed += 1;
        }
        for a in aliases {
            if insert_name_locked(&mut map, a, cover, platform, now) {
                changed += 1;
            }
        }
        changed
    }

    /// 从 `data/state/cover_index.json` 加载名字索引（启动时调用一次）。
    ///
    /// 文件缺失/损坏都只告警不致命：索引可再生，坏了就等下次 rebuild。
    pub fn load_name_index(&self, state_dir: &Path) {
        let path = state_dir.join(NAME_INDEX_FILE);
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        match serde_json::from_slice::<NameMap>(&bytes) {
            Ok(map) => {
                let n = map.len();
                *self.names.lock() = map;
                tracing::info!(names = n, "封面名字索引已加载");
            }
            // 兼容旧格式（`名字 → 单条`）：转换时放进该条自己的平台格，
            // 另一平台的同名条目等下次列表刷新补齐，不用重建。
            Err(_) => match serde_json::from_slice::<HashMap<String, NameEntry>>(&bytes) {
                Ok(old) => {
                    let n = old.len();
                    let mut map: NameMap = HashMap::with_capacity(n);
                    for (name, e) in old {
                        map.entry(name).or_default().insert(e.platform.clone(), e);
                    }
                    *self.names.lock() = map;
                    tracing::info!(names = n, "封面名字索引已加载（旧格式已迁移）");
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "cover_index.json 解析失败，忽略");
                }
            },
        }
    }

    /// 把名字索引原子写回 `data/state/cover_index.json`。
    ///
    /// 先写 `.tmp` 再 `rename`：中途崩溃不会留下半截 JSON。文件很小（几万条
    /// 也就几百 KB），同步写不构成瓶颈。
    pub fn persist_name_index(&self, state_dir: &Path) -> std::io::Result<()> {
        let dir = state_dir;
        std::fs::create_dir_all(dir)?;
        let path = dir.join(NAME_INDEX_FILE);
        let map = self.names.lock();
        let bytes = serde_json::to_vec_pretty(&*map).map_err(std::io::Error::other)?;
        drop(map);
        let tmp = dir.join(format!("{NAME_INDEX_FILE}.tmp"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn get(&self, key: &str) -> Option<Entry> {
        let now = vigilrec_config::clock::mono();
        let mut map = self.entries.lock();
        match map.get(key) {
            Some(e) if e.expires_at() > now => Some(e.clone()),
            Some(_) => {
                // 过期条目顺手清掉：不清会让索引只涨不落。
                map.remove(key);
                None
            }
            None => None,
        }
    }

    fn put_hit(&self, key: &str, mime: String, bytes: u64, ttl: Duration) {
        self.entries.lock().insert(
            key.to_string(),
            Entry::Hit {
                mime,
                bytes,
                expires: vigilrec_config::clock::mono() + ttl,
            },
        );
    }

    fn put_miss(&self, key: &str, reason: impl Into<String>, ttl: Duration) {
        self.entries.lock().insert(
            key.to_string(),
            Entry::Miss {
                reason: reason.into(),
                expires: vigilrec_config::clock::mono() + ttl,
            },
        );
    }
}

impl Entry {
    fn expires_at(&self) -> Instant {
        match self {
            Self::Hit { expires, .. } | Self::Miss { expires, .. } => *expires,
        }
    }
}

// ------------------------------------------------------------------ 键与路径

/// 缓存键使用的规范化 URL。
///
/// 三步归一化，其余 URL 原样：
///
/// 1. **剔除易变签名参数**（[`strip_preview_signature`]）。Stripchat 列表卡片
///    的封面是 `https://static-proxy.strpst.com/previews/...?token=<签名>&p=stripchat`，
///    `token` 每次下发都会变（`p` 只是来源标记）。URL 一变 `sha256` 键就变，
///    7 天正缓存实际一条都命中不了，每次打开列表都要回源 40+ 张图。
/// 2. **doppiocdn 缩略图时间戳分桶**（[`bucket_thumbs`]）。
/// 3. **FC2 缩略图快照秒分桶**（[`bucket_fc2_thumb`]）。
fn key_url(url: &str) -> String {
    bucket_fc2_thumb(&bucket_thumbs(&strip_preview_signature(url)))
}

/// 是否是「实时快照」类封面（内容分钟级变化）。
///
/// 只认三类已知形态，其余（头像、资料图、子平台 logo、多彩私有封面）一律按
/// 静态封面长期缓存：
/// - Stripchat doppiocdn `.../thumbs/<ts>/<id>`；
/// - Stripchat `static-proxy.strpst.com` / doppiocdn `.../previews/...`；
/// - FC2 `live-storage.fc2.com/thumb/<id>/...`。
fn is_live_snapshot(url: &str) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    let path = url_path(url);
    let strip_cdn = host.ends_with("strpst.com")
        || host.ends_with("doppiocdn.net")
        || host.ends_with("doppiocdn.com");
    (strip_cdn && (path.starts_with("/thumbs/") || path.contains("/previews/")))
        || (host == "live-storage.fc2.com" && path.starts_with("/thumb/"))
}

/// 按图片类型选正缓存时长：实时快照 30 分钟，静态封面/头像 7 天。
fn positive_ttl(url: &str) -> Duration {
    if is_live_snapshot(url) {
        SNAPSHOT_TTL
    } else {
        POSITIVE_TTL
    }
}

/// 把 FC2 缩略图 `live-storage.fc2.com/thumb/<id>/thumb.jpg?<unix秒>` 的快照秒
/// 按 10 分钟分桶。
///
/// 与 doppiocdn 同病：`?<unix秒>` 是抓取时刻的直播帧时间戳，每次刷新都变；
/// 直接做键等于永不命中，FC2 又必须走代理（直连被墙），整屏封面会反复回源、
/// 代理一抖就整排空白。分桶后同一房间 10 分钟内复用一张图。
fn bucket_fc2_thumb(url: &str) -> String {
    const BUCKET_SECS: u64 = 600;
    let Some(host) = url_host(url) else {
        return url.to_string();
    };
    if host != "live-storage.fc2.com" || !url_path(url).starts_with("/thumb/") {
        return url.to_string();
    }
    let Some((head, tail)) = url.split_once('?') else {
        return url.to_string();
    };
    let q = tail.split('#').next().unwrap_or("");
    // FC2 的快照参数是裸的 10 位 unix 秒（无 `key=`）；其它形态原样保留。
    if q.len() != 10 || !q.bytes().all(|b| b.is_ascii_digit()) {
        return url.to_string();
    }
    let Ok(ts) = q.parse::<u64>() else {
        return url.to_string();
    };
    format!("{head}?{}", ts - ts % BUCKET_SECS)
}

/// 是否是「签名参数每次下发都变」的预览图 URL。
///
/// 认两种：`static-proxy.strpst.com` 直接认平台域名；其它 CDN 必须路径含
/// `/previews/` 且是 strpst / doppiocdn 系（它们的预览图同样带 token）。
fn is_volatile_preview(url: &str) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    if host == "static-proxy.strpst.com" {
        return true;
    }
    let cdn = host.ends_with("strpst.com")
        || host.ends_with("doppiocdn.net")
        || host.ends_with("doppiocdn.com");
    cdn && url_path(url).contains("/previews/")
}

/// 取 URL 的 host（去 userinfo 与端口，不做完整 URL 解析）。
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split_once(':').map_or(host, |(h, _)| h);
    (!host.is_empty()).then_some(host)
}

/// 取 URL 的 path 段（不含 query / fragment）。
fn url_path(url: &str) -> &str {
    let Some(rest) = url.split_once("://").map(|(_, r)| r) else {
        return "";
    };
    let Some(start) = rest.find('/') else {
        return "";
    };
    let rest = &rest[start..];
    match rest.find(['?', '#']) {
        Some(end) => &rest[..end],
        None => rest,
    }
}

/// 剔除预览图里「每次下发都变」的签名参数（`token`、`p`），其余参数原样保留。
///
/// 只用于**做缓存键**；取图仍用原始 URL，签名 token 必须原样发给 CDN。
fn strip_preview_signature(url: &str) -> String {
    if !is_volatile_preview(url) {
        return url.to_string();
    }
    let Some((head, tail)) = url.split_once('?') else {
        return url.to_string();
    };
    let (query, fragment) = match tail.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (tail, None),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter(|kv| !matches!(kv.split('=').next(), Some("token" | "p")))
        .collect();
    let mut out = String::with_capacity(url.len());
    out.push_str(head);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// 把 doppiocdn 缩略图的时间戳按 10 分钟分桶。
///
/// Stripchat 的缩略图地址是 `https://img.doppiocdn.net/thumbs/<ts>/<id>`，
/// 其中 `<ts>` 是「当前直播帧的 unix 秒」，平台每次刷新探测都会返回新的
/// 时间戳。直接拿原始 URL 做键 → 每次刷新都是新 key，缓存永远 miss，
/// 封面每次都要走外站（代理抖动时就是几秒白块）。
///
/// 分桶后同一主播 10 分钟内复用同一张封面，跨桶自然换新图，兼顾「秒开」
/// 和「画面不过期」。
fn bucket_thumbs(url: &str) -> String {
    const BUCKET_SECS: u64 = 600;
    let Some(pos) = url.find("/thumbs/") else {
        return url.to_string();
    };
    let head_end = pos + "/thumbs/".len();
    let Some((ts, rest)) = url[head_end..].split_once('/') else {
        return url.to_string();
    };
    // 只认 10 位纯数字（unix 秒）；其它形态的 `/thumbs/` 路径原样保留。
    if ts.len() != 10 || rest.is_empty() || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return url.to_string();
    }
    let Ok(ts) = ts.parse::<u64>() else {
        return url.to_string();
    };
    format!("{}b{}/{}", &url[..head_end], ts / BUCKET_SECS, rest)
}

/// URL → 缓存键（sha256 十六进制）。
pub fn cache_key(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.trim().as_bytes());
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn cache_dir(st: &AppState) -> PathBuf {
    st.state_dir.join(CACHE_SUBDIR)
}

fn blob_path(st: &AppState, key: &str) -> PathBuf {
    cache_dir(st).join(key)
}

fn meta_path(st: &AppState, key: &str) -> PathBuf {
    // `.mime` 后缀与 blob 同键不同名，`GET` 时靠它还原 `Content-Type`。
    // 不用「blob 首行写 MIME」是因为那样读图要先切字符串，且图片损坏时更难判断。
    cache_dir(st).join(format!("{key}.mime"))
}

/// 从魔数判图片类型（`Content-Type` 缺失或不可信时的兜底）。
fn sniff_mime(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if body.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if body.len() > 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if body.starts_with(b"<svg") || body.starts_with(b"<?xml") {
        return Some("image/svg+xml");
    }
    None
}

/// 综合 `Content-Type` 与魔数判定 MIME。
///
/// **先看魔数**：上游返回的 `Content-Type` 经常是 `application/octet-stream`
/// 或干脆是 `text/html`（404 页面），信它会把错误页当图片存下来，前端 `<img>`
/// 解码失败又不触发 `onerror` 的情况很难查。魔数对不上就直接判非图片。
fn detect_mime(content_type: Option<&str>, body: &[u8]) -> Option<String> {
    let sniffed = sniff_mime(body)?;
    // `image/*` 的声明与魔数一致时用声明值（能区分 `image/jpg` 这类非标写法），
    // 不一致时仍以魔数为准。
    match content_type {
        Some(ct) if ct.to_ascii_lowercase().starts_with("image/") => Some(ct.to_string()),
        _ => Some(sniffed.to_string()),
    }
}

// ------------------------------------------------------------------ 路由

/// `GET /api/cover` 的查询参数。
#[derive(Debug, Deserialize)]
pub struct CoverQuery {
    /// 原始外站图片 URL。与 `n` 二选一（`n` 优先）。
    #[serde(default)]
    u: Option<String>,
    /// 主播名：按归一化名查名字索引（本地零外站），多彩借此复用鲍鱼半糖封面。
    #[serde(default)]
    n: Option<String>,
    /// 封面所属平台（可选）。仅用于同名封面池的**优先平台**（`?n=` 时先取
    /// 本平台的图再取对方平台的）；取图本身一律代理优先、直连兜底。
    #[serde(default)]
    p: Option<String>,
}

/// 回包元信息（`GET /api/cover/stat`）。
#[derive(Debug, Serialize)]
pub struct CoverStat {
    /// 索引条数。
    pub entries: usize,
    /// 名字索引条数。
    pub names: usize,
    /// 磁盘上的图片张数。
    pub files: usize,
    /// 磁盘占用字节数（实测）。
    pub bytes: u64,
    /// 索引里记录的正缓存字节数（与 `bytes` 不等说明盘上文件被外部动过）。
    pub indexed_bytes: u64,
    /// 目录绝对路径。
    pub dir: String,
}

/// 组装路由。
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/cover", get(fetch_cover).delete(clear_covers))
        .route("/api/cover/stat", get(cover_stat))
        .route("/api/cover/rebuild", post(rebuild_covers))
}

/// 一张封面的取用结果。
pub(crate) enum CoverOutcome {
    /// 已就绪（来自索引 / 磁盘 / 刚下载）。
    Ready {
        /// MIME。
        mime: String,
        /// 图片字节。
        bytes: Vec<u8>,
        /// 是否来自缓存（索引或磁盘）。
        from_cache: bool,
    },
    /// 失败；`source` 为 `neg`（命中负缓存）或 `miss`（本次取图失败）。
    Failed {
        /// 失败原因（回给前端的诊断头）。
        reason: String,
        /// 缓存来源标记。
        source: &'static str,
    },
}

/// 取图失败：`(最后使用的代理, 每条腿的失败明细)`。
type FetchFailure = (
    Option<vigilrec_net::ProxyConfig>,
    Vec<(Option<String>, vigilrec_net::AttemptError)>,
);

/// 一次「代理优先 → 直连兜底」取图（不含重试）。
async fn fetch_cover_once(
    st: &AppState,
    chain: &vigilrec_net::FallbackChain,
    cover_leg: vigilrec_net::ProxyLeg,
    url: &str,
    headers: &vigilrec_net::Headers,
) -> Result<vigilrec_net::HttpResponse, FetchFailure> {
    let via_proxy = vigilrec_net::run_chain(chain, None, 0, |proxy| {
        let url = url.to_string();
        let headers = headers.clone();
        async move {
            let client = st.legs.build_for(proxy.as_ref(), cover_leg).map_err(|e| {
                vigilrec_net::AttemptError::new(vigilrec_net::AttemptFailure::Config, e.to_string())
            })?;
            fetch_image(&client, &url, &headers).await
        }
    })
    .await
    .map(|out| out.value);
    match via_proxy {
        Ok(r) => Ok(r),
        Err((_used, failures)) => {
            tracing::debug!(
                error = failures
                    .last()
                    .map(|(_, e)| e.detail.as_str())
                    .unwrap_or(""),
                "封面代理取图失败，改走直连兜底"
            );
            match st.legs.build_for(None, cover_leg) {
                Ok(client) => fetch_image(&client, url, headers)
                    .await
                    .map_err(|e| (None, vec![(None, e)])),
                Err(e) => Err((
                    None,
                    vec![(
                        None,
                        vigilrec_net::AttemptError::new(
                            vigilrec_net::AttemptFailure::Config,
                            e.to_string(),
                        ),
                    )],
                )),
            }
        }
    }
}

/// 取一张封面并保证落盘：HTTP 展示与「添加房间预热」共用同一条路径。
pub(crate) async fn obtain_cover(st: &AppState, url: &str) -> CoverOutcome {
    let key = cache_key(&key_url(url));
    let cache = st.covers.clone();

    // 1) 正缓存：直接读盘。
    if let Some(Entry::Hit { mime, .. }) = cache.get(&key) {
        if let Ok(bytes) = tokio::fs::read(blob_path(st, &key)).await {
            return CoverOutcome::Ready {
                mime,
                bytes,
                from_cache: true,
            };
        }
        // 索引说命中但文件没了（被手动删过）：当成未命中，走取图。
    }
    // 2) 索引里没有但**盘上有**：重启后索引是空的，而 `data/state/covers/` 里的图
    //    还在。不在这里补一刀，每次重启都会把已经缓存好的封面重新打一遍外站
    //    ——鲍鱼 7/9 的子平台封面本来就是 404，用户会看到「上次好好的图，重启
    //    后又变回首字母」。读盘成功就顺手回填索引；但超过该类型的正缓存时长
    //    （快照 30 分钟 / 头像 7 天）就不再复用，回源取新图。
    let ttl = positive_ttl(url);
    if let Some((mime, bytes)) = load_blob(&cache_dir(st), &key, ttl).await {
        let len = bytes.len() as u64;
        cache.put_hit(&key, mime.clone(), len, ttl);
        return CoverOutcome::Ready {
            mime,
            bytes,
            from_cache: true,
        };
    }
    // 3) 负缓存：直接回占位，**不再打外站**。
    if let Some(Entry::Miss { reason, .. }) = cache.get(&key) {
        return CoverOutcome::Failed {
            reason,
            source: "neg",
        };
    }

    // 3.5) 多彩私有封面：走 7955 直连取图 + Rabbit 解密，完全不碰外站/代理。
    if parse_duocai_img(url).is_some() {
        return match fetch_duocai_cover(url).await {
            Ok(body) if body.is_empty() => {
                let reason = "多彩封面为空".to_string();
                cache.put_miss(&key, reason.clone(), NETWORK_FAIL_TTL);
                CoverOutcome::Failed {
                    reason,
                    source: "miss",
                }
            }
            Ok(body) if body.len() > MAX_BYTES => {
                let reason = format!("图片超过 {} KiB 上限", MAX_BYTES / 1024);
                cache.put_miss(&key, reason.clone(), NEGATIVE_TTL);
                CoverOutcome::Failed {
                    reason,
                    source: "miss",
                }
            }
            Ok(body) => {
                let Some(mime) = detect_mime(None, &body) else {
                    let reason = "多彩封面解密后不是图片".to_string();
                    cache.put_miss(&key, reason.clone(), NEGATIVE_TTL);
                    return CoverOutcome::Failed {
                        reason,
                        source: "miss",
                    };
                };
                let bytes = body.len() as u64;
                if let Err(e) = write_blob(st, &key, &mime, &body, false).await {
                    tracing::warn!(key = %key, error = %e, "多彩封面落盘失败，本次仍返回图片");
                } else {
                    cache.put_hit(&key, mime.clone(), bytes, ttl);
                }
                CoverOutcome::Ready {
                    mime,
                    bytes: body,
                    from_cache: false,
                }
            }
            Err(reason) => {
                cache.put_miss(&key, reason.clone(), NETWORK_FAIL_TTL);
                CoverOutcome::Failed {
                    reason,
                    source: "miss",
                }
            }
        };
    }

    // 3) 取图。**优先 upload 腿，但它必须真的配了代理**：常见配置里
    //    `net.proxies.upload` 留空（直连），而封面源（FC2 等）在国内网络直连
    //    不可达——此时继续走 upload 等于把所有封面变成 1x1 占位。upload 直连
    //    就回退 cdn 腿，借用已配置的代理。
    //
    //    走**降级链**而不是单例客户端：代理挂掉时 `LegRegistry` 会按
    //    `net.proxy_fallback` 退到直连。每腿单独计时 8s：正常直连只打一次，
    //    不会把首屏拖到十几秒。
    let cover_leg = if st.legs.is_direct(vigilrec_net::ProxyLeg::Upload) {
        vigilrec_net::ProxyLeg::Cdn
    } else {
        vigilrec_net::ProxyLeg::Upload
    };
    // 封面一律**代理优先、直连兜底**（不再按平台 `use_proxy` 分叉）。
    //
    // 实测 Stripchat 的 doppiocdn 缩略图直连 0.5s 可取，而走代理时 4s 超时很
    // 常见——只走代理会造成整屏 1x1 占位（「好多空白图」）。直连作为失败后的
    // 补充尝试没有副作用：直连也被墙/被 RST 时仍退化成占位。鲍鱼的
    // `jrbanquan.com` 头像只有代理能取到，所以顺序仍是「代理 → 直连」。
    let chain = st.legs.chain(cover_leg);
    let headers: vigilrec_net::Headers = vec![
        // 部分 CDN 对空 UA 直接 403。
        (
            "user-agent".to_string(),
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
                .to_string(),
        ),
        (
            "accept".to_string(),
            "image/avif,image/webp,image/*,*/*;q=0.8".to_string(),
        ),
    ];
    // 一次短退避重试覆盖瞬时连接失败：FC2 常见「代理到上游被 RST」、本地代理
    // 刚重启时的 connection refused，第二次往往就成功。只对 `Connect` 重试
    // （超时/配置错/解析失败重试只会把延迟翻倍），重试整体限 8s；仍失败才写
    // 15s 负缓存，交给前端 `_r` 补拉。
    let fetched = match fetch_cover_once(st, &chain, cover_leg, url, &headers).await {
        Ok(resp) => Ok(resp),
        Err(first) => {
            let retryable = first
                .1
                .last()
                .map(|(_, e)| e.failure == vigilrec_net::AttemptFailure::Connect)
                .unwrap_or(false);
            if !retryable {
                Err(first)
            } else {
                tokio::time::sleep(Duration::from_millis(300)).await;
                match tokio::time::timeout(
                    FETCH_TIMEOUT,
                    fetch_cover_once(st, &chain, cover_leg, url, &headers),
                )
                .await
                {
                    Ok(Ok(resp)) => Ok(resp),
                    Ok(Err(_second)) => Err(first),
                    Err(_) => Err(first),
                }
            }
        }
    };

    let resp = match fetched {
        Ok(resp) => resp,
        Err((_used, failures)) => {
            // 只保留最后一腿的原因：链上前面几腿的代理地址不该回给前端。
            let detail = failures
                .last()
                .map(|(_, e)| e.detail.clone())
                .unwrap_or_else(|| "取图失败".to_string());
            let reason = format!("取图失败：{detail}");
            // 网络类失败只短缓存：代理抖动不该把一张能取到的图钉死 10 分钟。
            cache.put_miss(&key, reason.clone(), NETWORK_FAIL_TTL);
            return CoverOutcome::Failed {
                reason,
                source: "miss",
            };
        }
    };

    if !(200..300).contains(&resp.status) {
        let reason = format!("上游返回 {}", resp.status);
        // 5xx / 429 是上游临时故障（限流、回源失败），跟网络抖动一样只短缓存；
        // 4xx 通常是永久性 URL 失效，才用 10 分钟负缓存。
        let ttl = if resp.status >= 500 || resp.status == 429 {
            NETWORK_FAIL_TTL
        } else {
            NEGATIVE_TTL
        };
        cache.put_miss(&key, reason.clone(), ttl);
        return CoverOutcome::Failed {
            reason,
            source: "miss",
        };
    }
    if resp.body.len() > MAX_BYTES {
        let reason = format!("图片超过 {} KiB 上限", MAX_BYTES / 1024);
        cache.put_miss(&key, reason.clone(), NEGATIVE_TTL);
        return CoverOutcome::Failed {
            reason,
            source: "miss",
        };
    }
    let ct = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str());
    let Some(mime) = detect_mime(ct, &resp.body) else {
        let reason = "响应不是图片".to_string();
        cache.put_miss(&key, reason.clone(), NEGATIVE_TTL);
        return CoverOutcome::Failed {
            reason,
            source: "miss",
        };
    };

    // 4) 落盘。写失败不影响本次返回——图已经在内存里了，下次再试。
    let bytes = resp.body.len() as u64;
    let snapshot = is_live_snapshot(url);
    if let Err(e) = write_blob(st, &key, &mime, &resp.body, snapshot).await {
        tracing::warn!(key = %key, error = %e, "封面落盘失败，本次仍返回图片");
    } else {
        cache.put_hit(&key, mime.clone(), bytes, ttl);
    }
    CoverOutcome::Ready {
        mime,
        bytes: resp.body,
        from_cache: false,
    }
}

/// 单次取图（8s 预算），供代理链与直连两条路径共用。
///
/// 不跟随底层客户端自动重定向，而是手动逐跳校验：公网 URL 302 到
/// `127.0.0.1` / 内网会绕过入口的字面 host 检查（SSRF）。
async fn fetch_image(
    client: &vigilrec_net::NetClient,
    url: &str,
    headers: &vigilrec_net::Headers,
) -> Result<vigilrec_net::HttpResponse, vigilrec_net::AttemptError> {
    let mut current = url.to_string();
    for hop in 0..=MAX_COVER_REDIRECTS {
        let resp = match tokio::time::timeout(
            FETCH_TIMEOUT,
            client.get_limited_no_redirect(&current, headers, MAX_BYTES),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(vigilrec_net::AttemptError::from_net(&e)),
            Err(_) => {
                return Err(vigilrec_net::AttemptError::new(
                    vigilrec_net::AttemptFailure::Timeout,
                    format!("取图超时（{}s）", FETCH_TIMEOUT.as_secs()),
                ))
            }
        };
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = resp
                .header("location")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(resp);
            };
            if hop >= MAX_COVER_REDIRECTS {
                return Err(vigilrec_net::AttemptError::new(
                    vigilrec_net::AttemptFailure::Config,
                    format!("封面重定向超过 {MAX_COVER_REDIRECTS} 次"),
                ));
            }
            let next = resolve_redirect(&current, loc);
            if vigilrec_config::security::validate_outbound_url(&next).is_err()
                || cover_host_is_private(&next)
            {
                return Err(vigilrec_net::AttemptError::new(
                    vigilrec_net::AttemptFailure::Config,
                    "封面重定向指向内网或非法地址".to_string(),
                ));
            }
            current = next;
            continue;
        }
        return Ok(resp);
    }
    unreachable!("循环最多 MAX_COVER_REDIRECTS + 1 次必然返回")
}

/// 相对 Location 按当前 URL 解析成绝对地址。
fn resolve_redirect(base: &str, loc: &str) -> String {
    match url::Url::parse(base).and_then(|b| b.join(loc)) {
        Ok(u) => u.to_string(),
        Err(_) => loc.to_string(),
    }
}

/// 预热：后台把封面拉下来落盘（添加房间时调用）。
///
/// 失败只记 debug，不影响添加房间：列表展示时 `GET /api/cover` 还会再按
/// 正常路径取一次。日志**不打 URL**（doppiocdn 的缩略图 URL 带 token）。
pub(crate) fn warm_cover(st: Arc<AppState>, url: String) {
    vigilrec_task::TaskSet::process_global().spawn("cover-warm", async move {
        let key = cache_key(&key_url(&url));
        match obtain_cover(&st, &url).await {
            CoverOutcome::Ready {
                bytes, from_cache, ..
            } => {
                tracing::debug!(key = %key, bytes = bytes.len(), from_cache, "封面预热完成");
            }
            CoverOutcome::Failed { source, .. } => {
                tracing::debug!(key = %key, source = %source, "封面预热失败");
            }
        }
    });
}

/// `GET /api/cover?u=<url>` 或 `?n=<name>`：命中返回图片字节，未命中取一次再返回。
async fn fetch_cover(State(st): State<Arc<AppState>>, Query(q): Query<CoverQuery>) -> Response {
    let name = q.n.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let url_arg = q.u.as_deref().map(str::trim).filter(|s| !s.is_empty());

    // n 优先：同名封面池。多彩与鲍鱼的图共用一个名字索引，先在**本地已落盘**
    // 的候选中找（跨平台共享），全都没缓存才按「本平台 → 对方平台」回源一次。
    if let Some(name) = name {
        if let Some(resp) = cover_by_name(&st, name, q.p.as_deref()).await {
            return resp;
        }
        // 名字没命中但给了 u：退回按 URL 取。
        let Some(u) = url_arg else {
            return placeholder_response("未找到该主播的封面", "miss");
        };
        return cover_by_url(&st, u).await;
    }
    let Some(u) = url_arg else {
        return placeholder_response("缺少 u 或 n 参数", "miss");
    };
    cover_by_url(&st, u).await
}

/// 按 URL 取图（本地缓存优先，未命中回源一次）。
async fn cover_by_url(st: &AppState, raw_url: &str) -> Response {
    // 多彩私有封面是内部伪 URL，不走外站合法性校验（取图由 kiwi::cover 直连）。
    if parse_duocai_img(raw_url).is_none() {
        if vigilrec_config::security::validate_outbound_url(raw_url).is_err() {
            return ApiError::bad_request(
                codes::COVER_BAD_URL,
                "封面地址不是合法的 http/https URL",
            )
            .into_response();
        }
        // validate_outbound_url 允许 localhost/内网（代理地址要用），但这里 u 是
        // 用户输入的任意 URL —— 不拦就是 SSRF（打本机 8080 / 云元数据）。
        if cover_host_is_private(raw_url) {
            return ApiError::bad_request(codes::COVER_BAD_URL, "封面地址不能指向内网或本机")
                .into_response();
        }
    }
    outcome_response(obtain_cover(st, raw_url).await)
}

/// 封面 URL 的 host 是否内网/本机地址（SSRF 防护，仅用于用户传入的封面地址）。
fn cover_host_is_private(raw: &str) -> bool {
    use std::net::IpAddr;
    let after = raw.split_once("://").map_or(raw, |(_, r)| r);
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => ipv4_is_private(v4),
        Ok(IpAddr::V6(v6)) => ipv6_is_private(v6),
        Err(_) => {
            // 纯数字/十六进制/点分数字写法（`2130706433`、`0x7f000001`、`127.1`）
            // 会被系统解析器当 IPv4，必须按同样规则判私网；解析不出直接拦。
            let numeric =
                host.chars().all(|c| c.is_ascii_digit() || c == '.') || host.starts_with("0x");
            if numeric {
                parse_legacy_ipv4(&host).is_none_or(ipv4_is_private)
            } else {
                false
            }
        }
    }
}

/// IPv4 私网/保留地址判定（含 CGNAT 100.64/10、0/8、保留段）。
fn ipv4_is_private(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (64..128).contains(&o[1]))
        || o[0] >= 240
}

/// IPv6 私网/保留地址判定（回环、未指定、ULA fc00::/7、链路本地 fe80::/10、
/// 站点本地 fec0::/10、IPv4 映射 `::ffff:a.b.c.d` 等）。
fn ipv6_is_private(v6: std::net::Ipv6Addr) -> bool {
    let seg = v6.segments();
    let ula = (seg[0] & 0xfe00) == 0xfc00;
    let link_local = (seg[0] & 0xffc0) == 0xfe80;
    let site_local = (seg[0] & 0xffc0) == 0xfec0;
    let v4_mapped = v6.to_ipv4_mapped().is_some_and(ipv4_is_private);
    let v4_compat = {
        // `::a.b.c.d`（已废弃的 IPv4-compatible）也按内嵌 IPv4 判。
        seg[0..6] == [0, 0, 0, 0, 0, 0] && v6 != std::net::Ipv6Addr::LOCALHOST
    };
    v6.is_loopback()
        || v6.is_unspecified()
        || ula
        || link_local
        || site_local
        || v4_mapped
        || v4_compat
}

/// 解析遗留 IPv4 写法（单整数 / 两段 / 三段 / 点分四段 / 0x 十六进制）。
fn parse_legacy_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for p in &parts {
        let n = if let Some(hex) = p.strip_prefix("0x") {
            u64::from_str_radix(hex, 16).ok()?
        } else if p.len() > 1 && p.starts_with('0') {
            u64::from_str_radix(p, 8).ok()?
        } else {
            p.parse::<u64>().ok()?
        };
        nums.push(n);
    }
    let v = match nums.len() {
        1 => u32::try_from(nums[0]).ok()?,
        2 => {
            let a = u8::try_from(nums[0]).ok()?;
            let b = u32::try_from(nums[1]).ok().filter(|v| *v <= 0xff_ffff)?;
            (u32::from(a) << 24) | b
        }
        3 => {
            let a = u8::try_from(nums[0]).ok()?;
            let b = u8::try_from(nums[1]).ok()?;
            let c = u32::try_from(nums[2]).ok().filter(|v| *v <= 0xffff)?;
            (u32::from(a) << 24) | (u32::from(b) << 16) | c
        }
        _ => {
            let a = u8::try_from(nums[0]).ok()?;
            let b = u8::try_from(nums[1]).ok()?;
            let c = u8::try_from(nums[2]).ok()?;
            let d = u8::try_from(nums[3]).ok()?;
            u32::from_be_bytes([a, b, c, d])
        }
    };
    Some(std::net::Ipv4Addr::from(v))
}

/// 按同名主播取图：两个平台的封面池互相补充，**本地有就直接返回**。
async fn cover_by_name(st: &AppState, name: &str, prefer: Option<&str>) -> Option<Response> {
    let norm = normalize_name(name);
    if norm.is_empty() {
        return None;
    }
    let entries = st.covers.name_entries(&norm, prefer);
    if entries.is_empty() {
        return None;
    }
    // 1) 本地已落盘优先：任一侧的图都在 `data/state/covers/` 里，命中即返回，
    //    不为另一侧再打一次网络。
    for e in &entries {
        let key = cache_key(&key_url(&e.cover));
        let ttl = positive_ttl(&e.cover);
        if let Some(Entry::Hit { mime, .. }) = st.covers.get(&key) {
            if let Ok(bytes) = tokio::fs::read(blob_path(st, &key)).await {
                return Some(image_response(mime, bytes, true));
            }
        }
        if let Some((mime, bytes)) = load_blob(&cache_dir(st), &key, ttl).await {
            st.covers
                .put_hit(&key, mime.clone(), bytes.len() as u64, ttl);
            return Some(image_response(mime, bytes, true));
        }
    }
    // 2) 本地都没有：按偏好顺序回源（多彩走自有 7955，鲍鱼走自己的网关）。
    let mut last: Option<CoverOutcome> = None;
    for e in entries {
        match obtain_cover(st, &e.cover).await {
            ready @ CoverOutcome::Ready { .. } => return Some(outcome_response(ready)),
            failed => last = Some(failed),
        }
    }
    last.map(outcome_response)
}

/// 取图结果 → HTTP 响应（命中返回图片，失败返回占位）。
fn outcome_response(out: CoverOutcome) -> Response {
    match out {
        CoverOutcome::Ready {
            mime,
            bytes,
            from_cache,
        } => image_response(mime, bytes, from_cache),
        CoverOutcome::Failed { reason, source } => placeholder_response(&reason, source),
    }
}

/// `POST /api/cover/rebuild`：重建名字索引，**不动磁盘图片**。
///
/// 数据源两路（对齐 `docs/02`）：
/// 1) redb `rooms` 表里每个房间的 `host_name` / `host_aliases` + `cover`；
/// 2) 实时拉一次鲍鱼半糖（449）房间列表，补全「从没在本机建过房间」的主播。
async fn rebuild_covers(State(st): State<Arc<AppState>>) -> ApiResult<Json<CoverStat>> {
    let mut from_rooms = 0usize;
    if let Some(repo) = st.repo.as_ref() {
        match repo.list_rooms() {
            Ok(records) => {
                for r in records {
                    if let Some(cover) = r.cover.as_deref() {
                        from_rooms += st.covers.capture_room_record(
                            &r.host_name,
                            &r.host_aliases,
                            cover,
                            &r.platform,
                        );
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "rebuild 读取 redb rooms 失败"),
        }
    }
    let mut from_449 = 0usize;
    for (platform, sub) in vigilrec_sources::capability::cover_warmup_sources() {
        let mut selectors = std::collections::BTreeMap::new();
        selectors.insert("sub".to_string(), sub);
        if let Ok(page) = st
            .platform
            .platform_candidates(
                platform,
                vigilrec_sources::add_model::CandidateQuery {
                    selectors,
                    q: String::new(),
                    limit: 120,
                    offset: 0,
                },
            )
            .await
        {
            from_449 += st.covers.capture_candidates(&page.items);
        }
    }
    if let Err(e) = st.covers.persist_name_index(&st.state_dir) {
        tracing::warn!(error = %e, "封面名字索引落盘失败");
        return Err(ApiError::unavailable("封面索引落盘"));
    }
    tracing::info!(
        from_rooms,
        from_449,
        total = st.covers.name_len(),
        "封面名字索引重建完成"
    );
    Ok(Json(cover_stat_snapshot(&st)))
}

/// 从磁盘读回一张已缓存的图（重启后回填索引用）。
///
/// 返回 `(mime, bytes)`。`.mime` 缺失或读不到时按魔数兜底——`.mime` 是后写的，
/// 进程正好在 `rename` 与写 `.mime` 之间被杀就会缺它，这时图本身是完好的，
/// 不该因为少了元数据就当成未缓存。
///
/// `max_age` 按图片类型区分（快照 30 分钟 / 头像 7 天）：文件 mtime 超过它就
/// 视为过期、当未命中处理，避免重启后把几天前的直播快照又当成新鲜缓存。
async fn load_blob(dir: &Path, key: &str, max_age: Duration) -> Option<(String, Vec<u8>)> {
    let path = dir.join(key);
    let meta = tokio::fs::metadata(&path).await.ok()?;
    if let Some(age_ms) = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| now_ms() - d.as_millis() as i64)
    {
        if age_ms > max_age.as_millis() as i64 {
            return None;
        }
    }
    let bytes = tokio::fs::read(&path).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }
    let mime = match tokio::fs::read_to_string(dir.join(format!("{key}.mime"))).await {
        Ok(s) if s.trim().starts_with("image/") => s.trim().to_string(),
        _ => sniff_mime(&bytes)?.to_string(),
    };
    Some((mime, bytes))
}

async fn write_blob(
    st: &AppState,
    key: &str,
    mime: &str,
    body: &[u8],
    snapshot: bool,
) -> std::io::Result<()> {
    let dir = cache_dir(st);
    tokio::fs::create_dir_all(&dir).await?;
    // 先写临时文件再 rename：中途失败不会留下半张图，而半张图会让 `<img>`
    // 解码失败却又能被下一次「文件存在」判定当成命中。
    let tmp = dir.join(format!("{key}.tmp"));
    tokio::fs::write(&tmp, body).await?;
    tokio::fs::rename(&tmp, blob_path(st, key)).await?;
    tokio::fs::write(meta_path(st, key), mime.as_bytes()).await?;
    // 快照档写标记 sidecar：淘汰时按标记单独限额/清理过期快照，不挤占静态封面。
    let marker = dir.join(format!("{key}.{SNAP_SUFFIX}"));
    if snapshot {
        let _ = tokio::fs::write(&marker, b"").await;
    } else {
        let _ = tokio::fs::remove_file(&marker).await;
    }
    note_blob_written(&dir, body.len() as u64, snapshot);
    Ok(())
}

/// 记一次落盘并（异步、单飞）确保缓存目录不超总上限 / 快照上限。
///
/// 首次调用会先扫一遍目录建立基线（懒执行：启动路径不扫几千个文件），
/// 之后按写入字节累加；快照写入额外每 5 分钟触发一次过期快照清理，超上限时
/// 后台线程按「最后落盘时间」从旧到新淘汰。
fn note_blob_written(dir: &Path, bytes: u64, snapshot: bool) {
    COVER_DISK_BYTES.fetch_add(bytes, Ordering::Relaxed);
    if snapshot {
        COVER_SNAPSHOT_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
    let scanned = COVER_DIR_SCANNED.load(Ordering::Relaxed);
    let over_total = COVER_DISK_BYTES.load(Ordering::Relaxed) > MAX_CACHE_BYTES;
    let over_snapshot = COVER_SNAPSHOT_BYTES.load(Ordering::Relaxed) > MAX_SNAPSHOT_BYTES;
    let now = u64::try_from(now_ms().max(0)).unwrap_or(0);
    let sweep_due = snapshot
        && now.saturating_sub(LAST_SNAPSHOT_SWEEP_MS.load(Ordering::Relaxed))
            >= SNAPSHOT_SWEEP_INTERVAL_MS as u64;
    if scanned && !over_total && !over_snapshot && !sweep_due {
        return;
    }
    if COVER_EVICTING.swap(true, Ordering::AcqRel) {
        return;
    }
    if sweep_due {
        LAST_SNAPSHOT_SWEEP_MS.store(now, Ordering::Relaxed);
    }
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (total, snap_total) = evict_covers(&dir);
        COVER_DISK_BYTES.store(total, Ordering::Relaxed);
        COVER_SNAPSHOT_BYTES.store(snap_total, Ordering::Relaxed);
        COVER_DIR_SCANNED.store(true, Ordering::Relaxed);
        COVER_EVICTING.store(false, Ordering::Release);
    });
}

/// 扫描封面目录：清理过期快照、按快照/总上限淘汰，返回 `(剩余总字节, 剩余快照字节)`。
///
/// 只删图片本体与其 `.mime` / `.snap` sidecar；内存索引不清，`obtain_cover`
/// 命中索引后读盘失败会回源重建，天然自愈。
fn evict_covers(dir: &Path) -> (u64, u64) {
    evict_covers_full(
        dir,
        MAX_CACHE_BYTES,
        EVICT_TARGET_BYTES,
        MAX_SNAPSHOT_BYTES,
        SNAPSHOT_EVICT_TARGET_BYTES,
        SNAPSHOT_TTL,
    )
}

/// 删除一个 blob 本体与全部 sidecar。
fn remove_blob_and_meta(path: &Path) -> bool {
    if std::fs::remove_file(path).is_err() {
        return false;
    }
    let key = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let _ = std::fs::remove_file(path.with_file_name(format!("{key}.mime")));
    let _ = std::fs::remove_file(path.with_file_name(format!("{key}.{SNAP_SUFFIX}")));
    true
}

/// 全参数版淘汰器（单测可注入阈值/时长）。
///
/// 顺序：① 过期快照（mtime 超过 `snapshot_ttl`）直接删；② 快照超 `max_snapshot`
/// 按 mtime 从旧到新删到 `snapshot_target`；③ 总量超 `max_total` 再把剩余文件按
/// mtime 从旧到新删到 `total_target`。
fn evict_covers_full(
    dir: &Path,
    max_total: u64,
    total_target: u64,
    max_snapshot: u64,
    snapshot_target: u64,
    snapshot_ttl: Duration,
) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let now = UNIX_EPOCH + Duration::from_millis(vigilrec_config::clock::wall_ms().max(0) as u64);
    let mut files: Vec<(SystemTime, u64, PathBuf, bool)> = Vec::new();
    let mut total = 0u64;
    let mut snap_total = 0u64;
    let mut removed = 0usize;
    let mut freed = 0u64;
    for e in entries.flatten() {
        let path = e.path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if name.ends_with(".mime")
            || name.ends_with(".tmp")
            || name.ends_with(&format!(".{SNAP_SUFFIX}"))
        {
            continue;
        }
        let Ok(meta) = e.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let snapshot = path
            .with_file_name(format!("{name}.{SNAP_SUFFIX}"))
            .exists();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        let size = meta.len();
        if snapshot {
            let expired = now
                .duration_since(mtime)
                .map(|age| age > snapshot_ttl)
                .unwrap_or(false);
            if expired && remove_blob_and_meta(&path) {
                removed += 1;
                freed += size;
                continue;
            }
            snap_total += size;
        }
        total += size;
        files.push((mtime, size, path, snapshot));
    }
    // ② 快照独立限额：只淘汰快照，不挤占静态封面。
    if snap_total > max_snapshot {
        let mut snaps: Vec<(SystemTime, u64, PathBuf)> = files
            .iter()
            .filter(|(_, _, _, s)| *s)
            .map(|(t, size, path, _)| (*t, *size, path.clone()))
            .collect();
        snaps.sort_by_key(|(t, _, _)| *t);
        let mut removed_keys = std::collections::HashSet::new();
        for (_, size, path) in snaps {
            if snap_total <= snapshot_target {
                break;
            }
            if remove_blob_and_meta(&path) {
                removed_keys.insert(path);
                total = total.saturating_sub(size);
                snap_total = snap_total.saturating_sub(size);
                freed += size;
                removed += 1;
            }
        }
        files.retain(|(_, _, p, s)| !(*s && removed_keys.contains(p)));
    }
    // ③ 总量限额（含静态封面）。
    if total > max_total {
        files.sort_by_key(|(t, _, _, _)| *t);
        for (_, size, path, snapshot) in files {
            if total <= total_target {
                break;
            }
            if remove_blob_and_meta(&path) {
                total = total.saturating_sub(size);
                if snapshot {
                    snap_total = snap_total.saturating_sub(size);
                }
                freed += size;
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            removed,
            freed_mb = freed / (1024 * 1024),
            remain_mb = total / (1024 * 1024),
            snapshot_mb = snap_total / (1024 * 1024),
            "封面缓存清理完成"
        );
    }
    (total, snap_total)
}

/// 旧签名兼容（单测用）：只看总量、不清理快照/过期。
#[cfg(test)]
fn evict_covers_with(dir: &Path, max: u64, target: u64) -> u64 {
    evict_covers_full(dir, max, target, u64::MAX, 0, Duration::MAX).0
}

fn image_response(mime: String, body: Vec<u8>, from_cache: bool) -> Response {
    let mut resp = Response::new(Body::from(body));
    let h = resp.headers_mut();
    if let Ok(v) = axum::http::HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    // 浏览器侧缓存 10 分钟而不是一天：封面 URL 虽带时间戳（内容不变），但传输
    // 中断产生的半截响应一旦被长缓存钉住，用户会一直看到碎图。短缓存 + 前端
    // `_r=N` 重试，坏响应能在一分钟内被换掉；正常封面命中本地缓存，代价可忽略。
    h.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("public, max-age=600, stale-while-revalidate=86400"),
    );
    h.insert(
        "x-cover-cache",
        axum::http::HeaderValue::from_static(if from_cache { "hit" } else { "miss" }),
    );
    resp
}

/// 占位响应：**不是 404**。
///
/// 前端 `<img>` 收到 404 会触发 `onerror`，但那是「图挂了」的语义；这里的情况
/// 是「这张封面本来就没有」，用 200 + 1x1 透明 PNG 让布局保持稳定——否则每个
/// 失效封面都退化成 `onerror` 分支，前端还得为「本来就是空的」与「刚失效了」
/// 维护两套状态。
///
/// 真正需要知道原因的调用方看 `x-cover-error` 头；`x-cover-cache` 的
/// `neg` / `miss` 区分「这次是读负缓存」还是「这次刚失败」——排查时看这两个值
/// 就知道负缓存有没有生效。
fn placeholder_response(reason: &str, cache_state: &'static str) -> Response {
    /// 1x1 全透明 PNG。
    const BLANK_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let mut resp = Response::new(Body::from(BLANK_PNG));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("image/png"),
    );
    // 占位不能长缓存：上游恢复后要能立刻看到真图。
    h.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    // HTTP 头只能是 ASCII，而 `reason` 是中文。百分号编码后放进去——直接
    // `from_str` 会返回 `Err`，`if let Ok` 会让这个头**静默消失**，排查时
    // 看不到任何线索（第一版就是这么写的，测试当场抓到了）。
    let ascii = url::form_urlencoded::byte_serialize(reason.as_bytes()).collect::<String>();
    if let Ok(v) = axum::http::HeaderValue::from_str(&ascii) {
        h.insert("x-cover-error", v);
    }
    h.insert(
        "x-cover-cache",
        axum::http::HeaderValue::from_static(cache_state),
    );
    resp
}

/// 汇总当前封面缓存状态（stat / clear / rebuild 共用）。
fn cover_stat_snapshot(st: &AppState) -> CoverStat {
    let dir = cache_dir(st);
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            // `.mime` 是元数据、`.tmp` 是写盘中间态，都不算图片。
            let ext = p.extension().and_then(|s| s.to_str());
            if matches!(ext, Some("mime" | "tmp" | "snap")) {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    files += 1;
                    bytes += m.len();
                }
            }
        }
    }
    CoverStat {
        entries: st.covers.len(),
        names: st.covers.name_len(),
        files,
        bytes,
        indexed_bytes: st.covers.bytes(),
        dir: std::fs::canonicalize(&dir)
            .unwrap_or(dir)
            .display()
            .to_string(),
    }
}

/// `GET /api/cover/stat`
async fn cover_stat(State(st): State<Arc<AppState>>) -> Json<CoverStat> {
    Json(cover_stat_snapshot(&st))
}

/// `DELETE /api/cover`：清空封面缓存（含名字索引与索引文件）。
///
/// 与 `POST /api/cache/clear` 分开：那个清的是**可再生模型**，这个是**外站
/// 图片副本**。合成一个端点会让人不敢点——「清模型」和「清图片」的风险不对等。
async fn clear_covers(State(st): State<Arc<AppState>>) -> ApiResult<Json<CoverStat>> {
    let dir = cache_dir(&st);
    let mut removed = 0usize;
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            if tokio::fs::remove_file(e.path()).await.is_ok() {
                removed += 1;
            }
        }
    }
    st.covers.clear();
    // 名字索引与图片一起清：图片没了，索引还留着会指向不存在的图。
    st.covers.name_clear();
    let _ = tokio::fs::remove_file(st.state_dir.join(NAME_INDEX_FILE)).await;
    // 容量基线一并归零（目录已空），下次写入不必再扫一遍。
    COVER_DISK_BYTES.store(0, Ordering::Relaxed);
    COVER_SNAPSHOT_BYTES.store(0, Ordering::Relaxed);
    LAST_SNAPSHOT_SWEEP_MS.store(0, Ordering::Relaxed);
    COVER_DIR_SCANNED.store(true, Ordering::Relaxed);
    tracing::info!(removed, "封面缓存（含名字索引）已清空");
    Ok(Json(CoverStat {
        entries: 0,
        names: 0,
        files: 0,
        bytes: 0,
        indexed_bytes: 0,
        dir: std::fs::canonicalize(&dir)
            .unwrap_or(dir)
            .display()
            .to_string(),
    }))
}

/// 给前端用的稳定 URL：`/api/cover?u=<编码后的原 URL>`。
///
/// 放在后端而不是前端拼，是因为「哪些平台需要走缓存」这个判断将来可能变
/// （比如某平台封面本来就同源）。前端只管调一个函数。
pub fn cover_url(raw: &str) -> String {
    format!(
        "/api/cover?u={}",
        url::form_urlencoded::byte_serialize(raw.trim().as_bytes()).collect::<String>()
    )
}

/// 判断路径是否落在封面缓存目录内（`DELETE` 之外还有 `fsguard` 校验用）。
pub fn is_cover_path(dir: &Path, p: &Path) -> bool {
    p.starts_with(dir.join(CACHE_SUBDIR))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn cache_key_is_stable_and_hex64() {
        let a = cache_key("https://x/a.png");
        let b = cache_key("  https://x/a.png  ");
        assert_eq!(a, b, "前后空白不该改变键");
        assert_eq!(a.len(), 64);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()));
    }

    #[test]
    fn cache_key_differs_per_url() {
        assert_ne!(cache_key("https://x/a.png"), cache_key("https://x/b.png"));
    }

    #[test]
    fn cover_host_is_private_blocks_loopback_and_lan() {
        for u in [
            "http://127.0.0.1:8080/x",
            "http://localhost/x",
            "http://192.168.1.5/a.jpg",
            "http://[::1]/x",
            "http://169.254.169.254/latest",
            "http://[fc00::1]/x",
            "http://[fe80::1]/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://2130706433/x",
            "http://0x7f000001/x",
            "http://127.1/x",
        ] {
            assert!(cover_host_is_private(u), "{u}");
        }
        for u in ["https://img.doppiocdn.net/a.jpg", "https://example.com/x"] {
            assert!(!cover_host_is_private(u), "{u}");
        }
    }

    #[test]
    fn key_url_drops_strpst_preview_signature() {
        // 同 path、不同签名 token → 同键（否则每次刷新都 miss，列表全量回源）。
        let a = "https://static-proxy.strpst.com/previews/abc/def.jpg?token=aaa&p=stripchat";
        let b = "https://static-proxy.strpst.com/previews/abc/def.jpg?token=bbb&p=stripchat";
        assert_eq!(key_url(a), key_url(b));
        // `p` 只是来源标记：有无都同键。
        let c = "https://static-proxy.strpst.com/previews/abc/def.jpg?token=aaa";
        assert_eq!(key_url(a), key_url(c));
        // 其它参数照留（尺寸之类会真的换图）。
        let d = "https://static-proxy.strpst.com/previews/abc/def.jpg?token=aaa&w=320";
        assert_ne!(key_url(a), key_url(d));
        // 路径不同 ≠ 同键。
        let e = "https://static-proxy.strpst.com/previews/abc/xyz.jpg?token=aaa";
        assert_ne!(key_url(a), key_url(e));
        // doppiocdn 系的 `/previews/` 同样剔签名；`/thumbs/` 的时间戳分桶不受影响。
        assert_eq!(
            key_url("https://img.doppiocdn.net/previews/x.jpg?token=1"),
            key_url("https://img.doppiocdn.net/previews/x.jpg?token=2")
        );
        assert_eq!(
            key_url("https://img.doppiocdn.net/thumbs/1796570970/228118018"),
            key_url("https://img.doppiocdn.net/thumbs/1796570980/228118018")
        );
        // 非预览图 URL（含 query）原样参与哈希。
        let other = "https://p3.douyinpic.com/aweme/100x100/a.jpeg?from=1";
        assert_eq!(key_url(other), other);
    }

    #[test]
    fn key_url_buckets_doppiocdn_thumbnail_timestamp() {
        // 同一 10 分钟桶内的时间戳变化 → 同一缓存键（避免每次刷新都 miss）。
        let a = "https://img.doppiocdn.net/thumbs/1796570970/228118018";
        let b = "https://img.doppiocdn.net/thumbs/1796570980/228118018";
        assert_eq!(key_url(a), key_url(b));
        // 跨桶 → 换新键（封面会换新图）。
        assert_ne!(
            key_url(a),
            key_url("https://img.doppiocdn.net/thumbs/1796571600/228118018")
        );
        // 非 thumbs / 非 10 位时间戳的 URL 原样保留。
        let other = "https://p3.douyinpic.com/aweme/100x100/a.jpeg?from=1";
        assert_eq!(key_url(other), other);
    }

    /// FC2 缩略图 `?<unix秒>` 同样按 10 分钟分桶：同桶复用、跨桶换新。
    #[test]
    fn key_url_buckets_fc2_thumb_timestamp() {
        let a = "https://live-storage.fc2.com/thumb/81081472/thumb.jpg?1791516444";
        let b = "https://live-storage.fc2.com/thumb/81081472/thumb.jpg?1791516500";
        assert_eq!(key_url(a), key_url(b), "同桶必须复用同一键");
        assert_ne!(
            key_url(a),
            key_url("https://live-storage.fc2.com/thumb/81081472/thumb.jpg?1791517100"),
            "跨桶要换新键"
        );
        // 别的域名带同样的裸时间戳不能误伤。
        let other = "https://x.example/thumb/a.jpg?1791516444";
        assert_eq!(key_url(other), other);
    }

    /// 实时快照（Stripchat 缩略图/预览、FC2 缩略图）用短 TTL；头像/logo 用长 TTL。
    #[test]
    fn snapshot_urls_get_short_ttl() {
        assert!(is_live_snapshot(
            "https://img.doppiocdn.net/thumbs/1797162180/83306615"
        ));
        assert!(is_live_snapshot(
            "https://static-proxy.strpst.com/previews/abc.jpg?token=x&p=stripchat"
        ));
        assert!(is_live_snapshot(
            "https://live-storage.fc2.com/thumb/81081472/thumb.jpg?1791516444"
        ));
        // 头像、子平台 logo、多彩私有封面都不是快照。
        assert!(!is_live_snapshot(
            "https://static-proxy.strpst.com/avatars/6/b/6/x-full"
        ));
        assert!(!is_live_snapshot(
            "https://jrbanquan.com/upload/avatar/1.jpg"
        ));
        assert!(!is_live_snapshot("duocai-img://240/u/abc.jpg"));
        assert_eq!(
            positive_ttl("https://img.doppiocdn.net/thumbs/1/2"),
            SNAPSHOT_TTL
        );
        assert_eq!(
            positive_ttl("https://static-proxy.strpst.com/avatars/6/b/6/x-full"),
            POSITIVE_TTL
        );
        assert!(SNAPSHOT_TTL < POSITIVE_TTL, "快照必须比头像短");
    }

    /// 盘上的快照超过快照 TTL 就当未命中（回源取新帧），头像档仍可复用。
    #[tokio::test]
    async fn load_blob_rejects_stale_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = cache_key("https://img.doppiocdn.net/thumbs/1797162180/83306615");
        let p = dir.path().join(&key);
        std::fs::write(&p, b"\xff\xd8\xffold-frame").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        let now = UNIX_EPOCH + Duration::from_millis(now_ms().max(0) as u64);
        f.set_modified(now - Duration::from_secs(3600)).unwrap();

        assert!(
            load_blob(dir.path(), &key, SNAPSHOT_TTL).await.is_none(),
            "1 小时前的快照超过 30 分钟 TTL，必须当未命中"
        );
        assert!(
            load_blob(dir.path(), &key, POSITIVE_TTL).await.is_some(),
            "同一张图按头像档（7 天）仍可复用"
        );
    }

    #[test]
    fn sniff_recognises_common_formats() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_mime(b"\xff\xd8\xffrest"), Some("image/jpeg"));
        assert_eq!(sniff_mime(b"GIF89arest"), Some("image/gif"));
        assert_eq!(sniff_mime(b"RIFF0000WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_mime(b"<svg xmlns="), Some("image/svg+xml"));
        assert_eq!(sniff_mime(b"<html>404</html>"), None);
    }

    #[test]
    fn detect_prefers_declared_image_type_but_falls_back_to_sniff() {
        // 声明与魔数一致 → 用声明（保留 `image/jpg` 这类非标写法）。
        assert_eq!(
            detect_mime(Some("image/jpg"), b"\xff\xd8\xffx").as_deref(),
            Some("image/jpg")
        );
        // 声明不是 image/*（404 页常是 text/html）→ 魔数说了算。
        assert_eq!(
            detect_mime(Some("text/html"), b"\x89PNG\r\n\x1a\nx").as_deref(),
            Some("image/png")
        );
        // 魔数对不上 → 直接判非图片，不让 HTML 落盘。
        assert_eq!(detect_mime(Some("image/png"), b"<html>").as_deref(), None);
    }

    #[test]
    fn negative_cache_is_recorded_and_expires_independently() {
        let c = CoverCache::new();
        c.put_miss("k", "上游返回 404", NEGATIVE_TTL);
        assert!(matches!(c.get("k"), Some(Entry::Miss { .. })));
        assert_eq!(c.len(), 1);
        c.clear();
        assert!(c.is_empty());
    }

    #[test]
    fn hit_entry_keeps_mime_and_size() {
        let c = CoverCache::new();
        c.put_hit("k", "image/png".to_string(), 1234, POSITIVE_TTL);
        match c.get("k") {
            Some(Entry::Hit { mime, bytes, .. }) => {
                assert_eq!(mime, "image/png");
                assert_eq!(bytes, 1234);
            }
            other => panic!("期望命中，实际 {other:?}"),
        }
    }

    #[test]
    fn cover_url_percent_encodes_the_query() {
        let u = cover_url("https://x/a b.png?t=1&y=2");
        assert!(u.starts_with("/api/cover?u="));
        assert!(!u.contains(' '), "空格必须编码，否则请求行非法");
        assert!(u.contains("%26") || u.contains("&y=2") || u.contains("%3D"));
    }

    /// 容量超限时按「最后落盘时间」淘汰最旧的图，删到目标水位为止。
    #[test]
    fn evict_drops_oldest_until_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 4 张 40B 的图，mtime 依次变新：k0 最旧、k3 最新。
        for i in 0..4u64 {
            let p = dir.path().join(format!("k{i}"));
            std::fs::write(&p, vec![0u8; 40]).expect("写图");
            std::fs::write(dir.path().join(format!("k{i}.mime")), b"image/jpeg").expect("写 mime");
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .expect("打开");
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i))
                .expect("设 mtime");
        }
        // 总 160B，上限 100B、目标 80B：删掉最旧两张后正好 80B。
        let remain = evict_covers_with(dir.path(), 100, 80);
        assert_eq!(remain, 80);
        assert!(!dir.path().join("k0").exists(), "最旧的必须被删");
        assert!(!dir.path().join("k0.mime").exists(), ".mime 要一起删");
        assert!(dir.path().join("k3").exists(), "最新的必须保留");

        // 未超上限时一张都不动。
        let remain2 = evict_covers_with(dir.path(), 1000, 800);
        assert_eq!(remain2, 80);
        assert!(dir.path().join("k2").exists());
    }

    /// 实时快照单独清理：过期快照直接删、快照超上限只淘汰快照，静态封面不动。
    #[test]
    fn snapshot_cache_is_pruned_and_capped_without_hurting_static_covers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let write = |name: &str, snapshot: bool, age: Duration| {
            let p = dir.path().join(name);
            std::fs::write(&p, vec![0u8; 40]).expect("写图");
            std::fs::write(dir.path().join(format!("{name}.mime")), b"image/jpeg")
                .expect("写 mime");
            if snapshot {
                std::fs::write(dir.path().join(format!("{name}.{SNAP_SUFFIX}")), b"")
                    .expect("写快照标记");
            }
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .expect("打开");
            f.set_modified(now - age).expect("设 mtime");
        };
        write("static", false, Duration::from_secs(3600));
        write("snap_expired", true, Duration::from_secs(2 * 3600));
        write("snap_old", true, Duration::from_secs(20 * 60));
        write("snap_new", true, Duration::from_secs(60));

        // 1) 只清过期快照：静态图和未过期快照都保留。
        let (total, snap) =
            evict_covers_full(dir.path(), 10_000, 8_000, 10_000, 8_000, SNAPSHOT_TTL);
        assert!(
            !dir.path().join("snap_expired").exists(),
            "过期快照应被删除"
        );
        assert!(!dir
            .path()
            .join(format!("snap_expired.{SNAP_SUFFIX}"))
            .exists());
        assert!(dir.path().join("static").exists());
        assert!(dir.path().join("snap_old").exists());
        assert!(dir.path().join("snap_new").exists());
        assert_eq!(total, 120);
        assert_eq!(snap, 80);

        // 2) 快照超独立上限：只淘汰最旧快照，静态封面保留。
        let (total, snap) = evict_covers_full(dir.path(), 10_000, 8_000, 60, 40, SNAPSHOT_TTL);
        assert!(!dir.path().join("snap_old").exists(), "最旧快照应被淘汰");
        assert!(dir.path().join("snap_new").exists());
        assert!(
            dir.path().join("static").exists(),
            "静态封面不能被快照限额误伤"
        );
        assert_eq!(snap, 40);
        assert_eq!(total, 80);
    }

    /// 重启后索引是空的，但盘上的图还在 —— `load_blob` 必须能把它们读回来。
    ///
    /// 这是「重启后封面全变回占位块」的回归测试：`CoverCache::new()` 每次启动都是
    /// 空索引，若 `fetch_cover` 只查索引、不查盘，缓存等于一次性使用。
    #[tokio::test]
    async fn blob_survives_a_fresh_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png = b"\x89PNG\r\n\x1a\nrest-of-bytes".to_vec();
        let key = cache_key("https://x/logo.png");
        std::fs::write(dir.path().join(&key), &png).unwrap();
        std::fs::write(dir.path().join(format!("{key}.mime")), b"image/png").unwrap();

        // 全新索引（等价于进程刚重启）。
        let cache = CoverCache::new();
        assert!(cache.is_empty(), "新进程的索引必须是空的");

        let (mime, bytes) = load_blob(dir.path(), &key, POSITIVE_TTL)
            .await
            .expect("必须能从盘读回");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, png);
    }

    /// `.mime` 是 `rename` 之后才写的：进程在两步之间被杀就会缺它。
    /// 图本身完好，不该因为少了元数据就当成未缓存。
    #[tokio::test]
    async fn blob_without_mime_meta_falls_back_to_sniffing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = cache_key("https://x/no-meta.png");
        std::fs::write(dir.path().join(&key), b"\xff\xd8\xffjpeg-bytes").unwrap();
        let (mime, _) = load_blob(dir.path(), &key, POSITIVE_TTL)
            .await
            .expect("魔数兜底");
        assert_eq!(mime, "image/jpeg");
    }

    #[tokio::test]
    async fn load_blob_rejects_non_image_and_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = cache_key("https://x/not-image");
        std::fs::write(dir.path().join(&key), b"<html>404</html>").unwrap();
        assert!(
            load_blob(dir.path(), &key, POSITIVE_TTL).await.is_none(),
            "HTML 不能被当图"
        );

        let key2 = cache_key("https://x/empty");
        std::fs::write(dir.path().join(&key2), b"").unwrap();
        assert!(
            load_blob(dir.path(), &key2, POSITIVE_TTL).await.is_none(),
            "空文件不能被当图"
        );
    }

    #[test]
    fn placeholder_is_a_valid_png() {
        let r = placeholder_response("上游返回 404", "miss");
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        // 头是百分号编码的（HTTP 头不能含非 ASCII），解回来必须等于原文。
        let raw = r
            .headers()
            .get("x-cover-error")
            .and_then(|v| v.to_str().ok())
            .expect("x-cover-error 必须存在");
        let decoded: String = url::form_urlencoded::parse(raw.as_bytes())
            .map(|(k, _)| k.into_owned())
            .collect();
        assert_eq!(decoded, "上游返回 404");
    }

    // ---------------------------------------------------- 名字规范化 + 名字索引

    #[test]
    fn normalize_name_folds_width_drops_noise_keeps_cjk() {
        // 全角 ASCII → 半角 + 小写。
        assert_eq!(normalize_name("ＡＢＣ　ＤＥＦ"), "abcdef");
        // emoji / 空白 / 标点全部过滤，CJK 保留。
        assert_eq!(normalize_name("幸运鹅🦢"), "幸运鹅");
        // 韩文谚文保留，空格去除，ASCII 小写。
        assert_eq!(normalize_name("살려주세요 OTL"), "살려주세요otl");
        // 纯数字原样。
        assert_eq!(normalize_name("1108222804"), "1108222804");
        // 零宽连接符 / 变体选择符等控制符被过滤。
        assert_eq!(normalize_name("a\u{200d}b\u{fe0f}c"), "abc");
        // 纯 emoji / 空串 → 空。
        assert_eq!(normalize_name("🫧🫧"), "");
        assert_eq!(normalize_name("   "), "");
    }

    #[test]
    fn normalize_name_unifies_typographic_variants() {
        // 不同书写风格（全角/半角、大小写、含 emoji）归一到同一键 → 可跨平台匹配。
        let a = normalize_name("A Bao 鲍鱼");
        let b = normalize_name("ａ ｂａｏ 鲍鱼🫧");
        assert_eq!(a, b);
    }

    fn room(name: &str, cover: &str) -> BaoyuRoom {
        BaoyuRoom {
            id: 1,
            room_id: 1,
            name: name.to_string(),
            title: String::new(),
            cover: cover.to_string(),
            online: false,
            viewers: 0,
            room_type: 0,
            paid: false,
            pay_type: 0,
            price: 0,
            pay_unit: String::new(),
            in_pk: false,
            pk_id: 0,
            channels: Vec::new(),
            live: false,
            menu: 0,
            city: String::new(),
            cover2: String::new(),
        }
    }

    #[test]
    fn insert_name_locked_skips_empty_and_dedups() {
        let mut map = HashMap::new();
        // 空名字 / 空封面 → 不写。
        assert!(!insert_name_locked(&mut map, "", "u", "baoyu", 1));
        assert!(!insert_name_locked(&mut map, "x", "", "baoyu", 1));
        // 首次写入 → true。
        assert!(insert_name_locked(&mut map, "A Bao", "u1", "baoyu", 1));
        // 同名同封面同平台 → false（列表每次刷新不重写文件）。
        assert!(!insert_name_locked(&mut map, "a-bao", "u1", "baoyu", 2));
        // 同名换封面 → true。
        assert!(insert_name_locked(&mut map, "A Bao", "u2", "baoyu", 3));
        // 归一化后名字相同（"a bao" == "abao"）。
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get("abao")
                .and_then(|slot| slot.get("baoyu"))
                .map(|e| e.cover.as_str()),
            Some("u2")
        );
        // 同名不同平台各占一格，互不覆盖（多彩 + 鲍鱼封面池共享）。
        assert!(insert_name_locked(
            &mut map,
            "A Bao",
            "duocai-img://256/u/1.jpg",
            "duocai",
            4
        ));
        assert_eq!(map.get("abao").map(HashMap::len), Some(2));
    }

    #[test]
    fn capture_rooms_builds_name_index_and_counts_changes() {
        let c = CoverCache::new();
        let rooms = vec![room("A Bao", "u1"), room("幸运鹅🦢", "u2")];
        assert_eq!(c.capture_rooms(&rooms, "baoyu"), 2);
        assert_eq!(c.name_len(), 2);
        // 重复捕获同一批 → 无变化。
        assert_eq!(c.capture_rooms(&rooms, "baoyu"), 0);
        // 封面恒为空串的多彩房间不会污染索引。
        assert_eq!(c.capture_rooms(&[room("多彩主播", "")], "duocai"), 0);
        assert_eq!(c.name_len(), 2);
    }

    #[test]
    fn capture_room_record_registers_current_name_and_aliases() {
        let c = CoverCache::new();
        let aliases = vec!["老名字".to_string(), "Old Name".to_string()];
        // host_name + 2 个别名 → 3 条。
        assert_eq!(
            c.capture_room_record("新名字", &aliases, "u1", "bantang"),
            3
        );
        assert_eq!(c.name_len(), 3);
        // 三个键都指向同一封面。
        for key in ["新名字", "老名字", "oldname"] {
            let e = c
                .name_entries(&normalize_name(key), None)
                .into_iter()
                .next()
                .expect("别名必须命中");
            assert_eq!(e.cover, "u1");
            assert_eq!(e.platform, "bantang");
        }
    }

    #[test]
    fn name_entries_prefers_platform_and_keeps_both_sides() {
        let c = CoverCache::new();
        c.capture_rooms(&[room("A Bao", "duocai-img://256/u/1.jpg")], "duocai");
        c.capture_rooms(&[room("A Bao", "https://cdn.example/abao.jpg")], "baoyu");
        // 同名两个平台各一格，候选数 2。
        let e = c.name_entries(&normalize_name("A Bao"), Some("duocai"));
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].platform, "duocai");
        assert_eq!(e[0].cover, "duocai-img://256/u/1.jpg");
        assert_eq!(e[1].platform, "baoyu");
        // 偏好另一个平台时顺序反过来（同名兜底按当前平台优先）。
        let e = c.name_entries(&normalize_name("A Bao"), Some("baoyu"));
        assert_eq!(e[0].platform, "baoyu");
    }

    #[test]
    fn name_index_persist_load_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let c = CoverCache::new();
        c.capture_rooms(&[room("A Bao", "u1")], "baoyu");
        c.persist_name_index(dir.path()).expect("落盘成功");
        assert!(dir.path().join(NAME_INDEX_FILE).exists());

        // 新实例（等价重启）从盘加载。
        let c2 = CoverCache::new();
        c2.load_name_index(dir.path());
        assert_eq!(c2.name_len(), 1);
        let e = c2
            .name_entries(&normalize_name("a bao"), None)
            .into_iter()
            .next()
            .expect("重启后仍能按名命中");
        assert_eq!(e.cover, "u1");
        assert_eq!(e.platform, "baoyu");
    }

    #[test]
    fn load_name_index_tolerates_missing_and_corrupt_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 缺失 → 不 panic、保持空。
        let c = CoverCache::new();
        c.load_name_index(dir.path());
        assert_eq!(c.name_len(), 0);
        // 损坏 → 忽略，不 panic。
        std::fs::write(dir.path().join(NAME_INDEX_FILE), b"{not json").unwrap();
        c.load_name_index(dir.path());
        assert_eq!(c.name_len(), 0);
    }

    #[test]
    fn name_clear_empties_index() {
        let c = CoverCache::new();
        c.capture_rooms(&[room("A Bao", "u1")], "baoyu");
        assert_eq!(c.name_len(), 1);
        c.name_clear();
        assert_eq!(c.name_len(), 0);
    }
}
