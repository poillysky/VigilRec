//! 声明式适配器侧载（D-05，`docs/06-框架基座与平台扩展规范.md` §8）。
//!
//! # 为什么是「声明式」而不是加载代码
//!
//! 参考 streamlink 的侧载插件是**可执行代码**（Python 模块，import 即执行）。
//! 本进程是常驻录制器，且配置目录在用户可写位置：加载任意代码等于把「谁能写
//! `data/adapters/`」变成「谁能在本机执行任意命令」。红线要求凭据与配置只在
//! 本地可写，但**可写不等于可信**。所以这里的侧载只接受**数据**：
//!
//! - 只能声明「这个平台的直播流地址怎么拼」——主机名 + 路径模板 + 容器类型；
//! - 不做页面抓取、不执行表达式、不读配置里的凭据；
//! - 不能覆盖内置平台（id 冲突直接丢弃），失败/损坏的清单安静跳过。
//!
//! # 一个清单长什么样
//!
//! ```yaml
//! id: example
//! hosts: [live.example.com]
//! stream_template: "https://live.example.com/{room}/index.m3u8"
//! kind: hls          # hls | flv | mp4 | ts，缺省 hls
//! ```
//!
//! `{room}` 会替换成房间 URL 的最后一段路径（去掉 query/fragment），只接受
//! `[A-Za-z0-9_-]{1,64}`。房间地址写 `https://live.example.com/abc123` 即可。
//!
//! # 信任边界（写进评审清单）
//!
//! 1. 只读 `data/adapters/*.yml|yaml`，不做递归、不跟随符号链接以外的路径穿越；
//! 2. 单文件 ≤ [`MAX_MANIFEST_BYTES`]、目录内最多 [`MAX_MANIFESTS`] 份；
//! 3. `stream_template` 必须是 `https://`，且不得指向回环/私有网段字面量；
//! 4. 清单不能声明凭据、请求头或代理——这些只来自 `config.yml`；
//! 5. 解析/校验失败只记 `warn` 并跳过，**内置适配器不受影响**。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::adapter::{AdapterCtx, SourceAdapter};
use crate::error::SourceError;
use crate::types::{LiveStatus, Probe, ProbeData, ProbeFlags, RoomRef, StreamPlan};

/// 侧载目录（相对配置文件所在目录）。
pub const SIDECAR_DIR: &str = "data/adapters";
/// 最多加载的清单数。
pub const MAX_MANIFESTS: usize = 16;
/// 单份清单最大字节数。
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// 流容器类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    /// HLS 清单（默认）。
    #[default]
    Hls,
    /// HTTP-FLV。
    Flv,
    /// 渐进 MP4。
    Mp4,
    /// MPEG-TS。
    Ts,
}

impl StreamKind {
    /// 用于诊断/事件的短名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Flv => "flv",
            Self::Mp4 => "mp4",
            Self::Ts => "ts",
        }
    }
}

/// 一份声明式适配器清单。
///
/// `deny_unknown_fields`：多写一个键就整份丢弃——静默忽略会让用户以为
/// 「我配了 headers 为什么没生效」，而真正的答案是它压根不被支持。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// 平台 id（与 `room.platform` 一致）。
    pub id: String,
    /// 归属主机（精确主机或其后代域）。
    pub hosts: Vec<String>,
    /// 流地址模板，必须含 `{room}`。
    pub stream_template: String,
    /// 容器类型，缺省 HLS。
    #[serde(default)]
    pub kind: StreamKind,
}

impl Manifest {
    /// 校验清单；返回首个错误原因（用于 `warn`，不抛给调用方）。
    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_empty() || self.id.len() > 32 {
            return Err("id 长度必须在 1..=32".into());
        }
        if !self
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err("id 只能是小写字母/数字/下划线/连字符".into());
        }
        if self.hosts.is_empty() || self.hosts.len() > 8 {
            return Err("hosts 必须在 1..=8 条".into());
        }
        for host in &self.hosts {
            let h = host.trim();
            if h.is_empty()
                || h.contains('/')
                || h.contains(':')
                || h.contains(char::is_whitespace)
                || !h.is_ascii()
            {
                return Err(format!("host `{host}` 不是裸主机名"));
            }
        }
        let tpl = self.stream_template.trim();
        let Some(rest) = tpl.strip_prefix("https://") else {
            return Err("stream_template 必须是 https://".into());
        };
        if rest.is_empty() {
            return Err("stream_template 缺少主机".into());
        }
        if tpl.matches("{room}").count() != 1 {
            return Err("stream_template 必须且只能含一个 {room}".into());
        }
        let host = rest.split('/').next().unwrap_or("");
        if is_loopback_or_private(host) {
            return Err("stream_template 不得指向回环/私有地址".into());
        }
        Ok(())
    }
}

/// 是否是回环/私有网段字面量（SSRF 兜底）。
///
/// 只拦字面量 IP：域名解析出的地址由 `vigilrec_net` 的出口策略管，这里不重复
/// 造 DNS 解析器。`localhost` 一并拦。
fn is_loopback_or_private(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = h.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// 取 URL 的主机名（小写、去端口、去 userinfo）。
fn host_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// 抽取房间号：URL 路径最后一段。
fn room_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let path = rest
        .split(['?', '#'])
        .next()?
        .split('/')
        .skip(1)
        .collect::<Vec<_>>();
    let last = path.last()?.trim();
    if last.is_empty() || last.len() > 64 {
        return None;
    }
    if !last
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(last.to_string())
}

/// 由清单构造的适配器。
pub struct DeclarativeAdapter {
    spec: Manifest,
    /// 稳定的平台名（`SourceAdapter::name` 要求 `&'static str`）。
    ///
    /// 泄漏是**有界**的：最多 [`MAX_MANIFESTS`] × 32 字节，且每个进程只发生一次
    /// （`load` 在装配期调用）。用 `Arc<str>` 会逼着把 trait 改成返回引用计数，
    /// 而平台名在上百处按 `&str` 传递，改名成本远大于这点常量内存。
    name: &'static str,
}

impl DeclarativeAdapter {
    /// 从已校验的清单构造。
    fn new(spec: Manifest) -> Self {
        let name: &'static str = Box::leak(spec.id.clone().into_boxed_str());
        Self { spec, name }
    }

    /// 平台插件（新格式 manifest）转成声明式适配器时使用；调用方保证已校验。
    pub(crate) fn from_validated(spec: Manifest) -> Self {
        Self::new(spec)
    }

    /// 清单快照（诊断用）。
    pub fn manifest(&self) -> &Manifest {
        &self.spec
    }

    /// 按房间号拼出流地址。
    fn stream_url(&self, room_id: &str) -> String {
        self.spec.stream_template.replace("{room}", room_id)
    }

    fn host_matches(&self, url: &str) -> bool {
        let Some(host) = host_of(url) else {
            return false;
        };
        self.spec
            .hosts
            .iter()
            .any(|h| host == *h || host.ends_with(&format!(".{}", h.trim())))
    }
}

#[async_trait]
impl SourceAdapter for DeclarativeAdapter {
    fn name(&self) -> &'static str {
        self.name
    }

    fn matches(&self, url: &str) -> bool {
        self.host_matches(url)
    }

    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError> {
        if !self.host_matches(room.url) {
            return Err(SourceError::Unsupported(format!(
                "`{}` 不负责该主机: {}",
                self.name, room.url
            )));
        }
        let room_id = room_of(room.url).ok_or_else(|| {
            SourceError::Unsupported(format!("无法从 URL 取房间号: {}", room.url))
        })?;
        let url = self.stream_url(&room_id);
        let cdn = ctx.http_for(vigilrec_config::ProfileLeg::Cdn);
        let http_status = if self.spec.kind == StreamKind::Hls {
            let resp = cdn
                .get(&url, &Vec::new())
                .await
                .map_err(SourceError::from)?;
            if !resp.is_success() {
                if let Some(status) = LiveStatus::from_http_status(resp.status) {
                    return Ok(Probe::offline(room.name, status));
                }
                return Err(SourceError::Upstream(format!(
                    "侧载 HLS 探测失败 status={}: {url}",
                    resp.status
                )));
            }
            let text = String::from_utf8_lossy(&resp.body);
            if !text
                .trim_start_matches('\u{feff}')
                .trim_start()
                .starts_with("#EXTM3U")
            {
                return Err(SourceError::Upstream(format!("响应不是合法 m3u8: {url}")));
            }
            resp.status
        } else {
            let status = cdn
                .head(&url, &Vec::new())
                .await
                .map_err(SourceError::from)?;
            if !(200..300).contains(&status) {
                if let Some(state) = LiveStatus::from_http_status(status) {
                    return Ok(Probe::offline(room.name, state));
                }
                return Err(SourceError::Upstream(format!(
                    "侧载直链探测失败 status={status}: {url}"
                )));
            }
            status
        };
        Ok(Probe {
            status: LiveStatus::Public,
            raw_status: Some(format!("sidecar http={http_status}")),
            flags: ProbeFlags::NONE,
            title: String::new(),
            streamer: room.name.to_string(),
            cover: None,
            opaque: Some(ProbeData(serde_json::json!({ "url": url }))),
        })
    }

    async fn resolve(&self, _ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError> {
        let url = probe
            .opaque
            .as_ref()
            .and_then(|d| d.0.get("url").and_then(|v| v.as_str()))
            .map(str::to_string)
            .ok_or_else(|| SourceError::Unsupported("侧载缺少流地址".into()))?;
        Ok(crate::adapters::generic::plan_for_url(url))
    }
}

/// 从目录加载侧载适配器；任何失败都只 `warn`，返回能用的部分。
///
/// `reserved` 是内置平台名：同 id 的清单一律丢弃——侧载的定位是**补平台**，
/// 不是**换平台**；允许覆盖等于把内置适配器的行为交给一份可写文件决定。
pub fn load(dir: &Path, reserved: &[&str]) -> Vec<Arc<dyn SourceAdapter>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "侧载目录不可读，跳过");
            return Vec::new();
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("yml") || e.eq_ignore_ascii_case("yaml")
                })
        })
        .collect();
    paths.sort();

    let mut out: Vec<Arc<dyn SourceAdapter>> = Vec::new();
    for path in paths.into_iter().take(MAX_MANIFESTS) {
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > MAX_MANIFEST_BYTES => {
                tracing::warn!(file = %path.display(), size = m.len(), "侧载清单过大，跳过");
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(file = %path.display(), error = %e, "侧载清单不可读，跳过");
                continue;
            }
        }
        let manifest = match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_yaml::from_str::<Manifest>(&s).map_err(|e| e.to_string()))
        {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(file = %path.display(), error = %e, "侧载清单解析失败，跳过");
                continue;
            }
        };
        if let Err(e) = manifest.validate() {
            tracing::warn!(file = %path.display(), id = %manifest.id, error = %e, "侧载清单校验失败，跳过");
            continue;
        }
        if reserved.iter().any(|r| *r == manifest.id) || out.iter().any(|a| a.name() == manifest.id)
        {
            tracing::warn!(file = %path.display(), id = %manifest.id, "侧载平台名与内置/其它清单冲突，跳过");
            continue;
        }
        tracing::info!(file = %path.display(), id = %manifest.id, kind = manifest.kind.as_str(), "已侧载声明式适配器");
        out.push(Arc::new(DeclarativeAdapter::new(manifest)));
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct MockHttp {
        status: u16,
        body: &'static [u8],
    }

    #[async_trait::async_trait]
    impl vigilrec_net::HttpClient for MockHttp {
        async fn get(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Ok(vigilrec_net::HttpResponse {
                status: self.status,
                body: self.body.to_vec(),
                headers: vec![],
            })
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _body: Vec<u8>,
        ) -> Result<vigilrec_net::HttpResponse, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
        async fn head(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
        ) -> Result<u16, vigilrec_net::NetError> {
            Ok(self.status)
        }
        async fn get_stream(
            &self,
            _url: &str,
            _headers: &vigilrec_net::Headers,
            _sink: &mut (dyn vigilrec_net::ChunkSink + Send),
        ) -> Result<vigilrec_net::StreamHead, vigilrec_net::NetError> {
            Err(vigilrec_net::NetError::Request("unused".into()))
        }
    }

    fn ctx(status: u16, body: &'static [u8], platform: &'static str) -> AdapterCtx {
        AdapterCtx::bare(
            Arc::new(MockHttp { status, body }),
            Arc::new(vigilrec_config::Config::default()),
            platform,
        )
    }

    fn manifest() -> Manifest {
        Manifest {
            id: "example".into(),
            hosts: vec!["live.example.com".into()],
            stream_template: "https://live.example.com/{room}/index.m3u8".into(),
            kind: StreamKind::Hls,
        }
    }

    #[test]
    fn valid_manifest_passes() {
        assert!(manifest().validate().is_ok());
    }

    #[test]
    fn hostile_manifests_are_rejected() {
        let mut m = manifest();
        m.id = "Bad Id".into();
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.stream_template = "http://live.example.com/{room}.m3u8".into();
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.stream_template = "https://127.0.0.1/{room}.m3u8".into();
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.stream_template = "https://live.example.com/index.m3u8".into();
        assert!(m.validate().is_err());
        let mut m = manifest();
        m.hosts = vec!["https://live.example.com/x".into()];
        assert!(m.validate().is_err());
    }

    #[test]
    fn unknown_key_is_rejected() {
        let yaml =
            "id: x\nhosts: [a.com]\nstream_template: 'https://a.com/{room}.m3u8'\nheaders: {}";
        assert!(serde_yaml::from_str::<Manifest>(yaml).is_err());
    }

    #[test]
    fn host_and_room_extraction() {
        let a = DeclarativeAdapter::new(manifest());
        assert!(a.matches("https://live.example.com/abc123"));
        assert!(a.matches("https://sub.live.example.com/abc123?x=1"));
        assert!(!a.matches("https://evil-example.com/abc123"));
        assert_eq!(
            room_of("https://live.example.com/abc123?x=1"),
            Some("abc123".into())
        );
        assert_eq!(
            room_of("https://live.example.com/a/b/room_2"),
            Some("room_2".into())
        );
        assert_eq!(room_of("https://live.example.com/"), None);
    }

    #[tokio::test]
    async fn probe_and_resolve_hls() {
        let a = DeclarativeAdapter::new(manifest());
        let room = RoomRef {
            platform: "example",
            url: "https://live.example.com/abc123",
            name: "r",
        };
        let p = a
            .probe(&ctx(200, b"#EXTM3U\n", "example"), &room)
            .await
            .unwrap();
        assert!(p.live());
        let plan = a.resolve(&ctx(200, b"", "example"), &p).await.unwrap();
        assert_eq!(plan.protocol(), "hls");
    }

    #[tokio::test]
    async fn probe_rejects_non_playlist_and_4xx_is_not_live() {
        // 与 generic 同口径：2xx 但返回错误页/鉴权页不是「在播」，要报 Upstream。
        let a = DeclarativeAdapter::new(manifest());
        let room = RoomRef {
            platform: "example",
            url: "https://live.example.com/abc123",
            name: "r",
        };
        assert!(a
            .probe(&ctx(200, b"<html>403</html>", "example"), &room)
            .await
            .is_err());
        // 4xx 能归类就回 offline，归不了就报错；两条路径都不得判成在播。
        let p = a.probe(&ctx(404, b"", "example"), &room).await;
        assert!(matches!(p, Ok(ref probe) if !probe.live()) || p.is_err());
    }

    #[test]
    fn loader_skips_bad_files_and_collisions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("good.yml"),
            "id: example\nhosts: [live.example.com]\nstream_template: 'https://live.example.com/{room}.m3u8'\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("bad.yml"), "id: [oops").unwrap();
        std::fs::write(
            dir.path().join("collide.yml"),
            "id: generic\nhosts: [x.com]\nstream_template: 'https://x.com/{room}.m3u8'\n",
        )
        .unwrap();
        let out = load(dir.path(), &["generic"]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name(), "example");
    }

    #[test]
    fn missing_dir_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("nope"), &["generic"]).is_empty());
    }
}
