//! `SourceAdapter` trait + `AdapterCtx`（对齐 06-L1适配器扩展规范 §3）。

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::SourceError;
use crate::types::{Probe, RoomRef, StreamPlan};

/// 适配器运行上下文（http 客户端 + 配置 + 平台名 + CDN 选路器）。
#[derive(Clone)]
pub struct AdapterCtx {
    /// 默认出口（api 腿）。**适配器内部不要直接用它发请求**——一律走
    /// [`Self::http_for`]，否则 CDN 请求会绕过 cdn 腿的域策略。
    pub http: Arc<dyn vigilrec_net::HttpClient>,
    pub cfg: Arc<vigilrec_config::Config>,
    pub platform: String,
    /// CDN 主机选路器（L2-14/L2-15）。
    ///
    /// `None` 时适配器按参考实现的固定顺序逐条试——多 TLD 平台在首次运行时
    /// 没有历史数据，选路器本来也给不出排序，所以这个默认值是合理的。
    /// 装配层挂上之后，同一 TLD 的历史实测时长会决定尝试顺序，模型就绪后
    /// 连「哪个 TLD 在这个时段快」也能预测（`CdnSelector::scored` 的 ML 分支）。
    pub cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    /// 本房间所属域的已解析策略（07§4.1）。
    ///
    /// 适配器要拿代理只能经 [`Self::proxy_for`]——**不得**自己去读
    /// `cfg.profiles.*` 或 `cfg.net.proxies.*`（04§12.4 硬规则 5）：
    /// 那等于把「平台级逐腿覆盖」这条规则在适配器里重写一遍，改一处漏一处。
    /// `None` 表示装配层没给（测试/最小上下文），此时一律当直连。
    pub profile: Option<Arc<vigilrec_config::ResolvedProfile>>,
    /// 出口腿端点（`None` = 没装配，[`Self::http_for`] 退回 `http`）。
    ///
    /// 适配器要「按腿发请求」必须经 [`Self::http_for`]：探测走 api 腿、拉 CDN
    /// 清单走 cdn 腿，两条腿的出口可以完全不同（07§4.1 平台级逐腿覆盖）。
    /// 拿 `http` 直接打 CDN 主机等于把 cdn 腿的域策略绕过去了。
    pub endpoints: Option<Arc<LegEndpoints>>,
    /// 编排层已持久化的平台内部 ID（当前仅 stripchat `modelId`）。
    ///
    /// 有它时适配器改走「按 ID 查询」的主路径——主播改名后 URL 里的旧用户名
    /// 已经查不到，只有 ID 还认人；没有它（新加房间 / 升级前的旧数据）就按
    /// URL 查询，并在 [`crate::types::Probe::set_source_id`] 里回填，编排层
    /// 下一轮就能带上（docs/04 §4）。
    pub known_source_id: Option<String>,
    /// 编排层已记住的主播展示名（`RoomRuntimeView.host_name`）。
    ///
    /// 用于「展示名不在探测接口里」的平台：探测拿不到
    /// 真实昵称时回退到这里，避免用 URL slug 覆盖已记住的真实名字；`None` 时
    /// 各适配器自行回落到标识符。
    pub known_host_name: Option<String>,
    /// ECH 客户端池（装配层按 `cfg.net.ech_hosts` 与每腿代理预建一次，全房间共享）。
    ///
    /// 只给 CDN 竞速的兜底腿用：直连全部 TLD 失败后，同一 URL 走 ECH 通道再打
    /// （对齐 `refs/StripchatRecorder/.../cdn.rs`）。取 Cdn 腿那份
    /// （`for_leg(ProxyLeg::Cdn)`）。`None` = 没装配（测试），只跑直连基线。
    pub ech: Option<Arc<vigilrec_net::EchByLeg>>,
}

/// 三条腿各自的出口客户端（装配层按本房间的域策略预建）。
///
/// 预建而不是在适配器里按需 `build_for`：一次探测最多两三条腿、每个客户端
/// 都要握 TLS 指纹配置，放在请求路径上等于每次请求重建一次。
#[derive(Clone)]
pub struct LegEndpoints {
    api: Arc<dyn vigilrec_net::HttpClient>,
    cdn: Arc<dyn vigilrec_net::HttpClient>,
    browse: Arc<dyn vigilrec_net::HttpClient>,
    upload: Arc<dyn vigilrec_net::HttpClient>,
}

impl LegEndpoints {
    /// 四腿齐全。
    pub fn new(
        api: Arc<dyn vigilrec_net::HttpClient>,
        cdn: Arc<dyn vigilrec_net::HttpClient>,
        browse: Arc<dyn vigilrec_net::HttpClient>,
        upload: Arc<dyn vigilrec_net::HttpClient>,
    ) -> Self {
        Self {
            api,
            cdn,
            browse,
            upload,
        }
    }

    /// 四腿共用同一个客户端（测试/直连场景）。
    pub fn uniform(client: Arc<dyn vigilrec_net::HttpClient>) -> Self {
        Self {
            api: client.clone(),
            cdn: client.clone(),
            browse: client.clone(),
            upload: client,
        }
    }

    /// 某条腿的客户端。
    pub fn get(&self, leg: vigilrec_config::ProfileLeg) -> &Arc<dyn vigilrec_net::HttpClient> {
        match leg {
            vigilrec_config::ProfileLeg::Api => &self.api,
            vigilrec_config::ProfileLeg::Cdn => &self.cdn,
            vigilrec_config::ProfileLeg::Browse => &self.browse,
            vigilrec_config::ProfileLeg::Upload => &self.upload,
        }
    }
}

impl std::fmt::Debug for LegEndpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegEndpoints").finish_non_exhaustive()
    }
}

impl AdapterCtx {
    /// 给测试与「不需要选路」的场景用的最小上下文。
    pub fn bare(
        http: Arc<dyn vigilrec_net::HttpClient>,
        cfg: Arc<vigilrec_config::Config>,
        platform: impl Into<String>,
    ) -> Self {
        Self {
            http,
            cfg,
            platform: platform.into(),
            cdn: None,
            profile: None,
            endpoints: None,
            known_source_id: None,
            known_host_name: None,
            ech: None,
        }
    }

    /// 挂上编排层已知的平台内部 ID（装配层调用）。
    pub fn with_source_id(mut self, id: Option<String>) -> Self {
        self.known_source_id = id;
        self
    }

    /// 挂上编排层已记住的主播展示名（装配层调用）。
    pub fn with_host_name(mut self, name: Option<String>) -> Self {
        self.known_host_name = name;
        self
    }

    /// 挂上按腿预建的出口（装配层调用）。
    pub fn with_endpoints(mut self, endpoints: LegEndpoints) -> Self {
        self.endpoints = Some(Arc::new(endpoints));
        self
    }

    /// 挂上本房间的域策略。
    pub fn with_profile(mut self, profile: Arc<vigilrec_config::ResolvedProfile>) -> Self {
        self.profile = Some(profile);
        self
    }

    /// 当前 `net.browser_profile` 对应的浏览器 UA（与 wreq 模拟档的 TLS/H2 指纹
    /// 同版本）。
    ///
    /// 需要把 UA 参与签名/查询参数的适配器（如抖音 `a_bogus`）必须用这个值，
    /// 保证「请求头由指纹栈给出的 UA」「签名用的 UA」「查询参数里的
    /// browser_version」三者同源，不得自己写死旧版本 UA 造成指纹分叉。
    pub fn browser_ua(&self) -> &'static str {
        vigilrec_net::profile::BrowserEmulation::from_name(&self.cfg.net.browser_profile)
            .user_agent()
    }

    /// 本平台某条腿的实际代理 URL（空串 = 直连）。
    ///
    /// 这是适配器侧**唯一**取代理的入口。
    ///
    /// 平台级 `use_proxy = false` 时**直接短路成直连**，域 Profile 与全局腿
    /// 一律不生效：那是「这个平台必须走家宽出口」这类硬约束，不能让某个域
    /// 的代理覆盖把它改回去。反过来说，`use_proxy = true` 只表示「允许走
    /// 代理」，具体走哪条腿仍由域 Profile 决定——两级开关是「允许」与
    /// 「指定」的关系，不是同一件事。
    pub fn proxy_for(&self, leg: vigilrec_config::ProfileLeg) -> String {
        if !self.platform_allows_proxy() {
            return String::new();
        }
        match &self.profile {
            Some(p) => p.proxy_for(&self.platform, leg),
            None => String::new(),
        }
    }

    /// 该平台是否允许走代理（配置缺失视为允许）。
    ///
    /// 缺省允许而不是缺省禁止：`platforms_cfg` 出厂是空表，若缺省禁止，所有
    /// 平台在用户第一次打开弹窗前都直连，而 `net.proxies.*` 里配好的代理会
    /// 静默失效——那是比「多走了一次代理」严重得多的错误。
    pub fn platform_allows_proxy(&self) -> bool {
        self.platform_cfg().map(|p| p.use_proxy).unwrap_or(true)
    }

    /// 本平台某条腿的出口客户端。
    ///
    /// 适配器**必须**经这里发请求，不要直接摸 [`Self::http`]：
    /// `http` 是装配层给的默认出口（api 腿），拿它去打 `edge-hls.*` 这类
    /// CDN 主机就等于让 cdn 腿的域级代理、限速、ECH 全部失效。
    pub fn http_for(&self, leg: vigilrec_config::ProfileLeg) -> Arc<dyn vigilrec_net::HttpClient> {
        match &self.endpoints {
            Some(e) => e.get(leg).clone(),
            None => self.http.clone(),
        }
    }

    /// 取该平台配置段（可能不存在）。
    pub fn platform_cfg(&self) -> Option<&vigilrec_config::PlatformConfig> {
        self.cfg.platforms_cfg.get(&self.platform)
    }
}

/// 平台适配器 trait（两段式：probe 轻量探测 + resolve 产 StreamPlan）。
#[async_trait]
pub trait SourceAdapter: Send + Sync {
    /// 平台标识，与配置 `room.platform`、文件名、能力矩阵一致。
    fn name(&self) -> &'static str;

    /// 快速判断 URL 是否归本平台管（不做网络请求）。
    fn matches(&self, url: &str) -> bool;

    /// 探测：是否在播 + 元信息。允许返回 `Probe{live:false}`（不是错误）。
    async fn probe(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Result<Probe, SourceError>;

    /// 解析：把 Probe 变成可消费的取流计划。
    async fn resolve(&self, ctx: &AdapterCtx, probe: &Probe) -> Result<StreamPlan, SourceError>;

    /// 断流/播放列表失效时的**轻量地址刷新**。
    ///
    /// 默认 `None` = 不支持，调用方回退「probe → resolve」慢路径。
    /// 能凭已缓存的媒体凭据（如 pandatv 的 `mediaCode + chatServer.token`）
    /// 直接换播放地址的适配器实现它：断流重连只打一次换址接口，而不是重新
    /// 探测整个房间。实现方拿不到凭据时必须返回 `None`，不能猜。
    async fn refresh_stream(&self, ctx: &AdapterCtx, room: &RoomRef<'_>) -> Option<StreamPlan> {
        let _ = (ctx, room);
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vigilrec_net::{ChunkSink, Headers, HttpResponse, NetError, StreamHead};

    /// 给跨模块测试用的最小假客户端（不关心被哪条腿打，只要不联网）。
    ///
    /// 别的适配器测试要构造 `AdapterCtx`，而 `Tagged` 是本模块私有的；
    /// 与其在每个适配器里各写一份 HttpClient，不如在这里开一个。
    pub(crate) fn fake_client() -> (Arc<dyn vigilrec_net::HttpClient>, Arc<AtomicUsize>) {
        let (c, hits) = Tagged::new("fake");
        (c as Arc<dyn vigilrec_net::HttpClient>, hits)
    }

    /// 记「被哪条腿打过」的假客户端。
    struct Tagged {
        tag: &'static str,
        hits: Arc<AtomicUsize>,
    }

    impl Tagged {
        fn new(tag: &'static str) -> (Arc<Self>, Arc<AtomicUsize>) {
            let hits = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    tag,
                    hits: hits.clone(),
                }),
                hits,
            )
        }
    }

    #[async_trait]
    impl vigilrec_net::HttpClient for Tagged {
        async fn get(&self, _url: &str, _headers: &Headers) -> Result<HttpResponse, NetError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                status: 200,
                headers: vec![("x-leg".into(), self.tag.into())],
                body: Vec::new(),
            })
        }
        async fn post(
            &self,
            _url: &str,
            _headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, NetError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                status: 200,
                headers: vec![("x-leg".into(), self.tag.into())],
                body: Vec::new(),
            })
        }
        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, NetError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok(200)
        }
        async fn get_stream(
            &self,
            _url: &str,
            _headers: &Headers,
            _sink: &mut (dyn ChunkSink + Send),
        ) -> Result<StreamHead, NetError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok(StreamHead {
                status: 200,
                headers: Vec::new(),
            })
        }
    }

    fn cfg() -> Arc<vigilrec_config::Config> {
        Arc::new(vigilrec_config::Config::default())
    }

    #[tokio::test]
    async fn http_for_returns_leg_specific_client() {
        let (api, api_hits) = Tagged::new("api");
        let (cdn, cdn_hits) = Tagged::new("cdn");
        let (browse, browse_hits) = Tagged::new("browse");
        let (upload, _upload_hits) = Tagged::new("upload");
        let ctx = AdapterCtx::bare(api.clone(), cfg(), "x").with_endpoints(LegEndpoints::new(
            api.clone(),
            cdn.clone(),
            browse.clone(),
            upload,
        ));

        let r = ctx
            .http_for(vigilrec_config::ProfileLeg::Cdn)
            .get("https://edge-hls.x/a.m3u8", &Vec::new())
            .await
            .unwrap();
        assert_eq!(r.header("x-leg"), Some("cdn"));
        assert_eq!(cdn_hits.load(Ordering::SeqCst), 1);
        assert_eq!(api_hits.load(Ordering::SeqCst), 0);

        let r = ctx
            .http_for(vigilrec_config::ProfileLeg::Browse)
            .get("https://x/", &Vec::new())
            .await
            .unwrap();
        assert_eq!(r.header("x-leg"), Some("browse"));
        assert_eq!(browse_hits.load(Ordering::SeqCst), 1);
        assert_eq!(api_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn http_for_falls_back_to_default_without_endpoints() {
        let (api, api_hits) = Tagged::new("api");
        let ctx = AdapterCtx::bare(api, cfg(), "x");
        let r = ctx
            .http_for(vigilrec_config::ProfileLeg::Cdn)
            .get("https://edge-hls.x/a.m3u8", &Vec::new())
            .await
            .unwrap();
        assert_eq!(r.header("x-leg"), Some("api"));
        assert_eq!(api_hits.load(Ordering::SeqCst), 1);
    }

    /// 平台级 `use_proxy = false` 必须把域 Profile 与全局腿一起短路掉。
    ///
    /// 早先这个开关只落盘不回读，UI 上拨到「直连」而请求照旧走代理——用户以为
    /// 已经把某个平台钉在家宽出口上，实际出口没变。
    #[test]
    fn use_proxy_false_forces_direct_even_with_profile() {
        let mut raw = vigilrec_config::Config::default();
        raw.net.proxies.cdn = "socks5://127.0.0.1:1080".into();
        raw.platforms_cfg.insert(
            "douyin".into(),
            vigilrec_config::PlatformConfig {
                use_proxy: false,
                ..Default::default()
            },
        );
        let profile = raw.resolve_profile(None);
        let (http, _) = Tagged::new("api");
        let ctx = AdapterCtx::bare(http, Arc::new(raw), "douyin").with_profile(Arc::new(profile));
        assert_eq!(
            ctx.proxy_for(vigilrec_config::ProfileLeg::Cdn),
            "",
            "use_proxy=false 时必须直连"
        );
        assert!(!ctx.platform_allows_proxy());

        // 同一个 profile 下换个平台就该走代理——证明短路是按平台生效的。
        let (http2, _) = Tagged::new("api");
        let ctx2 = AdapterCtx::bare(http2, cfg(), "stripchat");
        assert!(ctx2.platform_allows_proxy(), "配置缺失视为允许");
    }

    /// 配置里没有该平台条目时视为允许走代理。
    ///
    /// 缺省禁止会让出厂 `platforms_cfg: {}` 把所有平台变成直连，而用户在
    /// `net.proxies.*` 里配好的代理会静默失效。
    #[test]
    fn missing_platform_config_allows_proxy() {
        let (http, _) = Tagged::new("api");
        let ctx = AdapterCtx::bare(http, cfg(), "ghost");
        assert!(ctx.platform_allows_proxy());
    }

    #[test]
    fn uniform_endpoints_share_one_client() {
        let (c, hits) = Tagged::new("only");
        let eps = LegEndpoints::uniform(c);
        assert!(Arc::ptr_eq(
            eps.get(vigilrec_config::ProfileLeg::Api),
            eps.get(vigilrec_config::ProfileLeg::Cdn)
        ));
        assert!(Arc::ptr_eq(
            eps.get(vigilrec_config::ProfileLeg::Browse),
            eps.get(vigilrec_config::ProfileLeg::Cdn)
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
