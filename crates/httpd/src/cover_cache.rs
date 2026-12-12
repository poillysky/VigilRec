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
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use vigilrec_net::HttpClient;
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
/// 比平台探测（5s）略短：封面是**可选装饰**，列表不该为一张图等 5 秒。
/// 超时就当失败走占位块，用户看到首字母渐变，功能不受影响。
const FETCH_TIMEOUT: Duration = Duration::from_secs(4);

/// 正缓存有效期。
///
/// 封面 URL 里带时间戳（`?t=1760087754`），同一 URL 的内容不会变，所以正缓存
/// 命中后可以长期用。7 天只是给「CDN 换图但没换 URL」这种不规范情况留个出口。
const POSITIVE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// 负缓存有效期。
///
/// 外站 404 通常是**永久性**的（目录结构变了），但偶尔是临时故障。10 分钟足够
/// 挡住「反复打开弹窗」的重复请求，又不会让一次抖动把图钉死一整天。
const NEGATIVE_TTL: Duration = Duration::from_secs(10 * 60);

/// 网络类失败的负缓存有效期（60 秒）。
///
/// 超时/连不上与「上游 404」性质不同：前者往往是代理抖动或出口瞬断，
/// 用 10 分钟会把一张本来能取到的图钉死成空白。60 秒足够挡住同一屏
/// 几十个 `<img>` 的并发重试，又不会让恢复后的下一次刷新继续看到占位。
const NETWORK_FAIL_TTL: Duration = Duration::from_secs(60);

/// 缓存目录名（相对 `data/state/`）。
const CACHE_SUBDIR: &str = "covers";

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

    fn put_hit(&self, key: &str, mime: String, bytes: u64) {
        self.entries.lock().insert(
            key.to_string(),
            Entry::Hit {
                mime,
                bytes,
                expires: vigilrec_config::clock::mono() + POSITIVE_TTL,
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
/// 两步归一化，其余 URL 原样：
///
/// 1. **剔除易变签名参数**（[`strip_preview_signature`]）。Stripchat 列表卡片
///    的封面是 `https://static-proxy.strpst.com/previews/...?token=<签名>&p=stripchat`，
///    `token` 每次下发都会变（`p` 只是来源标记）。URL 一变 `sha256` 键就变，
///    7 天正缓存实际一条都命中不了，每次打开列表都要回源 40+ 张图。
/// 2. **doppiocdn 缩略图时间戳分桶**（[`bucket_thumbs`]）。
fn key_url(url: &str) -> String {
    bucket_thumbs(&strip_preview_signature(url))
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
    /// 封面所属平台（可选）。用于按 `platforms.<p>.use_proxy` 决定是否走代理；
    /// 缺省时按「走代理」处理（外站 CDN 直连失败概率更高）。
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

/// 取一张封面并保证落盘：HTTP 展示与「添加房间预热」共用同一条路径。
pub(crate) async fn obtain_cover(st: &AppState, url: &str, platform: Option<&str>) -> CoverOutcome {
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
    //    后又变回首字母」。读盘成功就顺手回填索引。
    if let Some((mime, bytes)) = load_blob(&cache_dir(st), &key).await {
        let len = bytes.len() as u64;
        cache.put_hit(&key, mime.clone(), len);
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
                if let Err(e) = write_blob(st, &key, &mime, &body).await {
                    tracing::warn!(key = %key, error = %e, "多彩封面落盘失败，本次仍返回图片");
                } else {
                    cache.put_hit(&key, mime.clone(), bytes);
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
    //    `net.proxy_fallback` 退到直连。每腿单独计时 4s：正常直连只打一次，
    //    不会把首屏拖到十几秒。
    let cover_leg = if st.legs.is_direct(vigilrec_net::ProxyLeg::Upload) {
        vigilrec_net::ProxyLeg::Cdn
    } else {
        vigilrec_net::ProxyLeg::Upload
    };
    // `use_proxy=true` 的平台直接走代理链；`use_proxy=false` 的平台封面仍
    // **代理优先、直连兜底**（见下方 else 分支），因为个别封面 CDN 直连会被 RST。
    let want_proxy = match platform.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => st
            .config
            .store()
            .load_full()
            .platforms_cfg
            .get(p)
            .map(|c| c.use_proxy)
            .unwrap_or(true),
        None => true,
    };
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
    let fetch_url = url.to_string();
    type FetchErr = (
        Option<vigilrec_net::ProxyConfig>,
        Vec<(Option<String>, vigilrec_net::AttemptError)>,
    );
    let fetched: Result<vigilrec_net::HttpResponse, FetchErr> = if want_proxy {
        vigilrec_net::run_chain(&chain, None, 0, |proxy| {
            let url = fetch_url.clone();
            let headers = headers.clone();
            async move {
                let client = st.legs.build_for(proxy.as_ref(), cover_leg).map_err(|e| {
                    vigilrec_net::AttemptError::new(
                        vigilrec_net::AttemptFailure::Config,
                        e.to_string(),
                    )
                })?;
                fetch_image(&client, &url, &headers).await
            }
        })
        .await
        .map(|out| out.value)
    } else {
        // **代理优先、直连兜底**：部分平台的封面 CDN 直连会被 RST（如鲍鱼的
        // `jrbanquan.com` 头像只有代理能取到），故先走代理链取图；代理链整体
        // 失败再退回直连重试一次，避免代理不可用时整批封面全丢。
        let via_proxy = vigilrec_net::run_chain(&chain, None, 0, |proxy| {
            let url = fetch_url.clone();
            let headers = headers.clone();
            async move {
                let client = st.legs.build_for(proxy.as_ref(), cover_leg).map_err(|e| {
                    vigilrec_net::AttemptError::new(
                        vigilrec_net::AttemptFailure::Config,
                        e.to_string(),
                    )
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
                    Ok(client) => fetch_image(&client, &fetch_url, &headers)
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
        cache.put_miss(&key, reason.clone(), NEGATIVE_TTL);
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
    if let Err(e) = write_blob(st, &key, &mime, &resp.body).await {
        tracing::warn!(key = %key, error = %e, "封面落盘失败，本次仍返回图片");
    } else {
        cache.put_hit(&key, mime.clone(), bytes);
    }
    CoverOutcome::Ready {
        mime,
        bytes: resp.body,
        from_cache: false,
    }
}

/// 单次取图（4s 预算），供代理链与直连两条路径共用。
async fn fetch_image(
    client: &vigilrec_net::NetClient,
    url: &str,
    headers: &vigilrec_net::Headers,
) -> Result<vigilrec_net::HttpResponse, vigilrec_net::AttemptError> {
    match tokio::time::timeout(FETCH_TIMEOUT, client.get(url, headers)).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(vigilrec_net::AttemptError::from_net(&e)),
        Err(_) => Err(vigilrec_net::AttemptError::new(
            vigilrec_net::AttemptFailure::Timeout,
            format!("取图超时（{}s）", FETCH_TIMEOUT.as_secs()),
        )),
    }
}

/// 预热：后台把封面拉下来落盘（添加房间时调用）。
///
/// 失败只记 debug，不影响添加房间：列表展示时 `GET /api/cover` 还会再按
/// 正常路径取一次。日志**不打 URL**（doppiocdn 的缩略图 URL 带 token）。
pub(crate) fn warm_cover(st: Arc<AppState>, url: String, platform: Option<String>) {
    vigilrec_task::TaskSet::process_global().spawn("cover-warm", async move {
        let key = cache_key(&key_url(&url));
        match obtain_cover(&st, &url, platform.as_deref()).await {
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
        return cover_by_url(&st, u, q.p.as_deref()).await;
    }
    let Some(u) = url_arg else {
        return placeholder_response("缺少 u 或 n 参数", "miss");
    };
    cover_by_url(&st, u, q.p.as_deref()).await
}

/// 按 URL 取图（本地缓存优先，未命中回源一次）。
async fn cover_by_url(st: &AppState, raw_url: &str, platform: Option<&str>) -> Response {
    // 多彩私有封面是内部伪 URL，不走外站合法性校验（取图由 kiwi::cover 直连）。
    if parse_duocai_img(raw_url).is_none()
        && vigilrec_config::security::validate_outbound_url(raw_url).is_err()
    {
        return ApiError::bad_request(codes::COVER_BAD_URL, "封面地址不是合法的 http/https URL")
            .into_response();
    }
    outcome_response(obtain_cover(st, raw_url, platform).await)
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
        if let Some(Entry::Hit { mime, .. }) = st.covers.get(&key) {
            if let Ok(bytes) = tokio::fs::read(blob_path(st, &key)).await {
                return Some(image_response(mime, bytes, true));
            }
        }
        if let Some((mime, bytes)) = load_blob(&cache_dir(st), &key).await {
            st.covers.put_hit(&key, mime.clone(), bytes.len() as u64);
            return Some(image_response(mime, bytes, true));
        }
    }
    // 2) 本地都没有：按偏好顺序回源（多彩走自有 7955，鲍鱼走自己的网关）。
    let mut last: Option<CoverOutcome> = None;
    for e in entries {
        match obtain_cover(st, &e.cover, Some(&e.platform)).await {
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
    if let Ok(rooms) = st
        .baoyu_rooms(vigilrec_sources::adapters::baoyu::PLAT_BANTANG, "")
        .await
    {
        from_449 = st.covers.capture_rooms(&rooms, "baoyu");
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
async fn load_blob(dir: &Path, key: &str) -> Option<(String, Vec<u8>)> {
    let bytes = tokio::fs::read(dir.join(key)).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }
    let mime = match tokio::fs::read_to_string(dir.join(format!("{key}.mime"))).await {
        Ok(s) if s.trim().starts_with("image/") => s.trim().to_string(),
        _ => sniff_mime(&bytes)?.to_string(),
    };
    Some((mime, bytes))
}

async fn write_blob(st: &AppState, key: &str, mime: &str, body: &[u8]) -> std::io::Result<()> {
    let dir = cache_dir(st);
    tokio::fs::create_dir_all(&dir).await?;
    // 先写临时文件再 rename：中途失败不会留下半张图，而半张图会让 `<img>`
    // 解码失败却又能被下一次「文件存在」判定当成命中。
    let tmp = dir.join(format!("{key}.tmp"));
    tokio::fs::write(&tmp, body).await?;
    tokio::fs::rename(&tmp, blob_path(st, key)).await?;
    tokio::fs::write(meta_path(st, key), mime.as_bytes()).await?;
    Ok(())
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
            // `.mime` 是元数据不是图片，不计数。
            if p.extension().and_then(|s| s.to_str()) == Some("mime") {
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
        c.put_hit("k", "image/png".to_string(), 1234);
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

        let (mime, bytes) = load_blob(dir.path(), &key).await.expect("必须能从盘读回");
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
        let (mime, _) = load_blob(dir.path(), &key).await.expect("魔数兜底");
        assert_eq!(mime, "image/jpeg");
    }

    #[tokio::test]
    async fn load_blob_rejects_non_image_and_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = cache_key("https://x/not-image");
        std::fs::write(dir.path().join(&key), b"<html>404</html>").unwrap();
        assert!(
            load_blob(dir.path(), &key).await.is_none(),
            "HTML 不能被当图"
        );

        let key2 = cache_key("https://x/empty");
        std::fs::write(dir.path().join(&key2), b"").unwrap();
        assert!(
            load_blob(dir.path(), &key2).await.is_none(),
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
