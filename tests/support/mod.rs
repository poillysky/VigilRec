//! 集成测试共用支撑：mock CDN、路径助手、ffmpeg 探测。
//!
//! 为什么不用本地 HTTP 服务：`PlaylistSource` 与 `SegmentFetcher` 都是 trait，
//! 直接实现它们就能把「网络」替换成「从 `tests/fixtures/` 读文件」，
//! 不必起端口、不必处理端口占用与 IPv6 绑定差异，测试也不会因为
//! 某个平台的防火墙弹窗而偶发超时。真实的 HTTP 栈由 `crates/net` 的
//! 单元测试与 `crates/capture` 的 `SegmentDownloader` 测试覆盖，
//! 这一层只验证「编排 + 落盘 + 归档」是否正确。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use vigilrec_capture::{
    CancelFlag, DownloadJob, DownloadRateLimiter, FetchedPlaylist, PlaylistSource, SegmentFetcher,
    SegmentOutcome,
};
use vigilrec_media::ingest::IngestError;
use vigilrec_media::m3u8::parse_media_playlist;

/// fixture 根目录（编译期定位，避免依赖运行时 cwd）。
pub fn fixtures_dir() -> PathBuf {
    // `CARGO_MANIFEST_DIR` 是 `tests/`，fixture 就在它下面。
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// fMP4 黄金样本目录。
pub fn fmp4_dir() -> PathBuf {
    fixtures_dir().join("hls_fmp4")
}

/// TS 黄金样本目录。
pub fn ts_dir() -> PathBuf {
    fixtures_dir().join("hls_ts")
}

/// FLV 黄金样本。
pub fn flv_sample() -> PathBuf {
    fixtures_dir().join("flv").join("sample.flv")
}

/// 读 fixture 目录里的 m3u8 文本。
pub fn read_playlist(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("index.m3u8")).expect("fixture playlist must exist")
}

/// 把 m3u8 解析成 `MediaPlaylist`（base_url 用 `file://` 占位，
/// 因为解析器只做相对 URL 拼接，不校验 scheme 可达性）。
pub fn parse_fixture_playlist(dir: &Path) -> vigilrec_media::m3u8::MediaPlaylist {
    let text = read_playlist(dir);
    parse_media_playlist(&text, "https://cdn.example.test/hls/", None)
        .expect("fixture playlist must parse")
}

/// mock 清单源：每次 `fetch` 都返回同一份解析好的清单。
///
/// `repeat` 控制同一份清单能被取几次——实时流的清单是「每次都相同或增长」的，
/// 只返回一次的源会让主循环第二轮就判 `NoNewSegments` 停线，
/// 测不出「按序写完再正常结束」的路径。
pub struct MockPlaylist {
    playlist: vigilrec_media::m3u8::MediaPlaylist,
    url: String,
    remaining: AtomicU64,
    fail_after: Option<u64>,
}

impl MockPlaylist {
    /// 无限次返回（配 `#EXT-X-ENDLIST` 的清单会在第一轮就正常结束）。
    pub fn endless(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            playlist: parse_fixture_playlist(dir),
            url: "https://cdn.example.test/hls/index.m3u8".to_string(),
            remaining: AtomicU64::new(u64::MAX),
            fail_after: None,
        })
    }

    /// 只返回 `n` 次，之后报传输错误（模拟清单拉取断网）。
    pub fn limited(dir: &Path, n: u64) -> Arc<Self> {
        Arc::new(Self {
            playlist: parse_fixture_playlist(dir),
            url: "https://cdn.example.test/hls/index.m3u8".to_string(),
            remaining: AtomicU64::new(n),
            fail_after: None,
        })
    }

    /// 每次返回后追加一个新分片（模拟直播增长），`extra` 为追加次数。
    ///
    /// 实现方式是复制最后一片并改 `seq`/`url`——真实直播每片内容不同，
    /// 但落盘校验只关心「字节数与序号连续」，内容相同不影响断言，
    /// 却让 fixture 不必准备几十个样本文件。
    pub fn growing(dir: &Path, extra: usize) -> Arc<Self> {
        let mut playlist = parse_fixture_playlist(dir);
        let template = playlist.segments.last().cloned().expect("need one segment");
        let base_seq = template.seq;
        for i in 1..=extra as u64 {
            let mut seg = template.clone();
            seg.seq = base_seq + i;
            seg.url = format!("https://cdn.example.test/hls/grow{i}.m4s");
            playlist.segments.push(seg);
        }
        Arc::new(Self {
            playlist,
            url: "https://cdn.example.test/hls/index.m3u8".to_string(),
            remaining: AtomicU64::new(u64::MAX),
            fail_after: None,
        })
    }
}

#[async_trait]
impl PlaylistSource for MockPlaylist {
    async fn fetch(&self) -> Result<FetchedPlaylist, IngestError> {
        if let Some(limit) = self.fail_after {
            if self.remaining.load(Ordering::SeqCst) == 0 {
                return Err(IngestError::Transport("mock 清单拉取失败".into()));
            }
            let _ = limit;
        }
        if self.remaining.fetch_sub(1, Ordering::SeqCst) == 0 {
            return Err(IngestError::Transport("mock 清单已用尽".into()));
        }
        Ok(FetchedPlaylist::new(
            self.url.clone(),
            self.playlist.clone(),
        ))
    }
}

/// mock 分片源：按 URL 末段文件名从 fixture 目录读字节。
///
/// 缺文件时按 `404` 处理（返回 `Skipped`），这样 `grow*.m4s` 这种
/// 「清单里有但磁盘没有」的片段会走真实的「永久失效 → 记 GAP」路径，
/// 而不是被 mock 悄悄补成成功。
pub struct MockFetcher {
    dir: PathBuf,
    calls: AtomicU64,
    missing: Vec<String>,
}

impl MockFetcher {
    pub fn new(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            dir: dir.to_path_buf(),
            calls: AtomicU64::new(0),
            missing: Vec::new(),
        })
    }

    /// 指定若干文件名按 404 处理（其余照常）。
    pub fn with_missing(dir: &Path, missing: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            dir: dir.to_path_buf(),
            calls: AtomicU64::new(0),
            missing: missing.iter().map(|s| (*s).to_string()).collect(),
        })
    }

    /// 已被请求的分片数。
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    fn file_for(&self, url: &str) -> PathBuf {
        let name = url.rsplit('/').next().unwrap_or(url);
        self.dir.join(name)
    }
}

#[async_trait]
impl SegmentFetcher for MockFetcher {
    async fn fetch(
        &self,
        job: &DownloadJob,
        _limiter: &DownloadRateLimiter,
        cancel: &CancelFlag,
    ) -> SegmentOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return SegmentOutcome::Cancelled;
        }
        let name = job.url.rsplit('/').next().unwrap_or(&job.url).to_string();
        if self.missing.iter().any(|m| m == &name) {
            return SegmentOutcome::Skipped {
                reason: "HTTP 404".to_string(),
                attempts: 1,
                evicted: true,
            };
        }
        let src = self.file_for(&job.url);
        let Ok(bytes) = std::fs::read(&src) else {
            return SegmentOutcome::Skipped {
                reason: format!("fixture 缺失：{}", src.display()),
                attempts: 1,
                evicted: false,
            };
        };
        SegmentOutcome::Downloaded {
            bytes: bytes.len() as u64,
            attempts: 1,
            data: bytes,
        }
    }
}

/// 当前墙钟毫秒（`i64`，与 `SessionRunner::run(start_ms)` 同口径）。
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 找可用的 ffprobe；没有就返回 `None`，调用方跳过依赖真实探测的断言。
///
/// CI 上不保证装了 ffmpeg，把「没装」与「录坏了」区分开：
/// 前者跳断言，后者必须失败。
pub fn find_ffprobe() -> Option<String> {
    for cand in [
        "/opt/homebrew/bin/ffprobe",
        "/usr/local/bin/ffprobe",
        "/usr/bin/ffprobe",
    ] {
        if Path::new(cand).is_file() {
            return Some(cand.to_string());
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let p = Path::new(dir).join("ffprobe");
            if p.is_file() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// 目录总字节数（递归）。
pub fn dir_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                stack.push(entry.path());
            } else {
                total += md.len();
            }
        }
    }
    total
}
