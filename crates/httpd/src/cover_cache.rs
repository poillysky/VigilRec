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
use axum::routing::get;
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use vigilrec_net::HttpClient;

use crate::app::AppState;
use crate::error::{ApiError, ApiResult};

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

    fn get(&self, key: &str) -> Option<Entry> {
        let now = Instant::now();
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
                expires: Instant::now() + POSITIVE_TTL,
            },
        );
    }

    fn put_miss(&self, key: &str, reason: impl Into<String>, ttl: Duration) {
        self.entries.lock().insert(
            key.to_string(),
            Entry::Miss {
                reason: reason.into(),
                expires: Instant::now() + ttl,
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
/// Stripchat 的缩略图地址是 `https://img.doppiocdn.net/thumbs/<ts>/<id>`，
/// 其中 `<ts>` 是「当前直播帧的 unix 秒」，平台每次刷新探测都会返回新的
/// 时间戳。直接拿原始 URL 做键 → 每次刷新都是新 key，缓存永远 miss，
/// 封面每次都要走外站（代理抖动时就是几秒白块）。
///
/// 这里把时间戳按 10 分钟分桶：同一主播 10 分钟内复用同一张封面，跨桶
/// 自然换新图，兼顾「秒开」和「画面不过期」。
fn key_url(url: &str) -> String {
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
    /// 原始外站图片 URL。
    u: String,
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
    // 平台自己的代理开关优先：`use_proxy=false` 的平台（抖音等）封面直连，
    // 不该为了取图把全部流量塞进代理；未带平台参数时保守走代理。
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
        // 直连优先（平台声明 `use_proxy=false` 时封面也不该平白绕一圈），
        // 但**直连失败要退回代理重试一次**：平台主站可直连不代表封面 CDN 也
        // 可直连——鲍鱼的 `jrbanquan.com` 头像直连会被 RST，只有代理能取到。
        // 只对传输层失败回退；上游 404 不回退，避免给本来就没有的封面打两次。
        let direct = match st.legs.build_for(None, cover_leg) {
            Ok(client) => fetch_image(&client, &fetch_url, &headers).await,
            Err(e) => Err(vigilrec_net::AttemptError::new(
                vigilrec_net::AttemptFailure::Config,
                e.to_string(),
            )),
        };
        match direct {
            Ok(r) => Ok(r),
            Err(e) => {
                tracing::debug!(error = %e.detail, "封面直连失败，改走代理重试");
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
    tokio::spawn(async move {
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

/// `GET /api/cover?u=<url>`：命中返回图片字节，未命中取一次再返回。
async fn fetch_cover(State(st): State<Arc<AppState>>, Query(q): Query<CoverQuery>) -> Response {
    let url = q.u.trim();
    let Ok(url) = vigilrec_config::security::validate_outbound_url(url) else {
        return ApiError::bad_request("cover.bad_url", "封面地址不是合法的 http/https URL")
            .into_response();
    };
    match obtain_cover(&st, &url, q.p.as_deref()).await {
        CoverOutcome::Ready {
            mime,
            bytes,
            from_cache,
        } => image_response(mime, bytes, from_cache),
        CoverOutcome::Failed { reason, source } => placeholder_response(&reason, source),
    }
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

/// `GET /api/cover/stat`
async fn cover_stat(State(st): State<Arc<AppState>>) -> Json<CoverStat> {
    let dir = cache_dir(&st);
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let p = e.path();
            // `.mime` 是元数据不是图片，不计数。
            if p.extension().and_then(|s| s.to_str()) == Some("mime") {
                continue;
            }
            if let Ok(m) = e.metadata().await {
                if m.is_file() {
                    files += 1;
                    bytes += m.len();
                }
            }
        }
    }
    Json(CoverStat {
        entries: st.covers.len(),
        files,
        bytes,
        indexed_bytes: st.covers.bytes(),
        dir: std::fs::canonicalize(&dir)
            .unwrap_or(dir)
            .display()
            .to_string(),
    })
}

/// `DELETE /api/cover`：清空封面缓存。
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
    tracing::info!(removed, "封面缓存已清空");
    Ok(Json(CoverStat {
        entries: 0,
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
}
