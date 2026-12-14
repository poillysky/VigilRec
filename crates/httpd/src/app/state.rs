//! `AppState`：共享状态、控制接缝注入与热重载入口。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::auth::Authenticator;
use crate::error::{ApiError, ApiResult};
use crate::events::{BusEvent, EventBus};
use crate::fs_watch::{ChangeKind, FsChange};
use crate::fsguard::PathGuard;
use crate::state::ConfigEditor;
use vigilrec_config::metrics::PipelineMetrics;
use vigilrec_config::obs::now_wall_ms;
use vigilrec_config::status::{Liveness, Readiness};
use vigilrec_config::store::ConfigStore;

use super::control::{NoopControl, PostControl, RoomControl};
use super::registry::RuntimeRegistry;
use super::reload::{reload_ech, reload_lifecycle, reload_notify, reload_proxy};

/// 默认就绪探针：配置可读 + 输出盘水位可开新录制。
///
/// **不把「redb 可写」写进默认集**：`AppState::new` 时 `repo` 还是 `None`
/// （由 `with_repo` 后注入），此时加一条恒失败的 db 探针会让 `/readyz`
/// 在纯 API 模式下永久 503。db 探针由装配层在拿到 `Repo` 后自行追加。
pub fn default_readiness(
    config: &Arc<ConfigEditor>,
    lifecycle: &Arc<Mutex<vigilrec_capture::LifecycleSet>>,
) -> Readiness {
    let mut r = Readiness::new();

    let store = config.store().clone();
    r.register("config", move || {
        let cfg = store.load_full();
        if cfg.output.staging.trim().is_empty() {
            return Err("output.staging 为空".to_string());
        }
        Ok(())
    });

    // 按域探盘（12§9.1）：每个 profile 有自己的 `storage_root` 与 `disk_watermark`。
    // 用整机口径会把「NSFW 小盘满了」误报成「整机不可用」，也会把「FSW 大盘还宽裕」
    // 误当成「NSFW 还能录」——两个域一起停或一起放行，都是错的。
    let lifecycle = lifecycle.clone();
    r.register("disk", move || {
        let guard = lifecycle.lock();
        for d in guard.domains() {
            let wm = d.watermark();
            for path in d
                .staging_roots()
                .iter()
                .map(std::path::PathBuf::as_path)
                .chain(std::iter::once(d.archive()))
            {
                if !path.exists() {
                    // 目录还没建出来不算不就绪：首次启动时 staging 由录制层创建，
                    // 这里判失败会让新装实例永远起不来。
                    continue;
                }
                let space = vigilrec_state::disk::probe_disk(path)
                    .map_err(|e| format!("[{}] {} 探测失败：{e}", d.domain(), path.display()))?;
                if vigilrec_state::disk::judge(space, wm) == vigilrec_state::disk::WaterLevel::Stop
                {
                    return Err(format!(
                        "[{}] {} 剩余 {:.1}%（低于停录水位）",
                        d.domain(),
                        path.display(),
                        space.available_pct()
                    ));
                }
            }
        }
        Ok(())
    });

    r
}

pub struct AppState {
    /// 配置编辑器（唯一写入口）。
    pub config: Arc<ConfigEditor>,
    /// 事件总线（流水通道）。
    pub bus: Arc<Mutex<EventBus>>,
    /// 房间实时状态权威缓存（状态通道，SSE 从这里订阅）。
    pub state_hub: Arc<Mutex<vigilrec_capture::StateHub>>,
    /// 鉴权。
    pub auth: Arc<Mutex<Authenticator>>,
    /// 房间运行态。
    pub runtime: Arc<RuntimeRegistry>,
    /// 文件系统白名单。
    pub fs: Arc<PathGuard>,
    /// 录制引擎。
    pub control: Arc<dyn RoomControl>,
    /// 后处理。
    pub post: Arc<dyn PostControl>,
    /// 状态库（可选：未初始化时相关端点返 503）。
    pub repo: Option<Arc<vigilrec_state::repo::Repo>>,
    /// 进程启动时刻（ms）。
    pub started_ms: i64,
    /// 存活信号（主循环每轮 beat）。
    pub liveness: Arc<Liveness>,
    /// 就绪探针集合。
    pub readiness: Arc<Readiness>,
    /// 指标注册表。
    pub metrics: Arc<PipelineMetrics>,
    /// 通知分发中枢（`18§5` / N-10：改 `alert` 配置后热重载）。
    pub notify: Arc<vigilrec_notify::NotifyHub>,
    /// 代理三腿注册表（PX-2：`PUT /api/config` 后热加载）。
    pub legs: Arc<vigilrec_net::LegRegistry>,
    /// 代理出口跟踪（PX-6：出口 IP 漂移检测）。
    pub exits: Arc<vigilrec_net::ExitTracker>,
    /// 最近一次单腿探测结果（PX-6 周期任务写、`/api/proxy/status` 读）。
    ///
    /// 键是腿名；周期任务与手动 `/api/proxy/test` 共用同一份缓存，避免出现
    /// 「刚测过但状态页看不到」或两套结果互相覆盖。
    pub proxy_last: Arc<Mutex<std::collections::BTreeMap<String, crate::proxy_api::LastProbe>>>,
    /// 指纹档名（探测时复用同一档，避免「探测能通、录制不通」）。
    pub profile_name: String,
    /// 自更新进度槽（`update-progress` SSE 的唯一来源）。
    pub update: Arc<crate::update_api::UpdateSlot>,
    /// 文件变更队列（`fs-change` SSE 的生产源，按路径防抖后入队）。
    pub fs_changes: Arc<Mutex<VecDeque<FsChange>>>,
    /// SSE 帧版本号（单调递增，供前端丢弃旧帧）。
    frame_version: AtomicU64,
    /// 域磁盘生命周期（12§9.1）：一域一实例，各自探各自的盘、各自的留存策略。
    ///
    /// 放在 `AppState` 而不是 `Engine` 里，是因为就绪探针、`/api/system/disk`、
    /// 观测快照三处都要读它，而这三处只拿到 `AppState`。装配层用
    /// [`AppState::with_lifecycle`] 注入与调度器共享的同一份。
    pub lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>,
    /// ECH 客户端池句柄（22§2.2）：按腿各一份（base 带该腿代理），借用配置与
    /// 各目标主机的 ECHConfigList 由借用源域动态解析。Api 腿常态 ECH，
    /// CDN 腿只作竞速兜底。
    ///
    /// 是可热替换的**句柄**而不是裸 `Arc`：`net.ech_hosts` / `net.browser_profile`
    /// 改了要整体换池（见 [`crate::app::reload_ech`]），读取方每次取当前快照。
    pub ech: vigilrec_net::EchPool,
    /// 运行态目录（`data/state/`）：`/api/cache` 靠它定位可再生的缓存文件。
    ///
    /// 不放进 `AppState::new` 的必填参数，是因为纯路由单测没有数据目录；
    /// 未注入时缓存端点按「无缓存」返回，而不是 panic 或 503。
    pub state_dir: PathBuf,
    /// 凭据目录（`data/secrets/`）：访问密码等落盘位置。
    ///
    /// 与运行态分开放：`state/` 可整体备份/迁移，`secrets/` 不进备份产物。
    pub secrets_dir: PathBuf,
    /// 在线预测引擎（L2-15）：`/api/cache` 要读样本条数与模型就绪态。
    ///
    /// 与 `Engine` 共享同一份 `Arc`——各持一份会让「清完缓存但预测引擎
    /// 还拿着旧样本」，清缓存看起来没生效。
    pub predictor: Option<Arc<vigilrec_net::PredictionEngine>>,
    /// CDN 选路器（L2-14）：清缓存要连同它的内存评分账一起归零，
    /// 否则退出时 `CdnStateGuard` 会把刚删掉的 `cdn_selector.json` 写回去。
    pub cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    /// 封面图缓存索引（`/api/cover`）。
    ///
    /// 图片本体在 `data/state/covers/`，内存只留「键 → MIME/到期」的索引。放在
    /// `AppState` 而不是某个 `Engine` 字段里，是因为它**与录制无关**：任何
    /// 页面渲染封面都走它，而 `Engine` 在只读路由单测里根本不存在。
    pub covers: Arc<crate::cover_cache::CoverCache>,
    /// 通用房间列表瞬时防抖（`/api/platforms/nsfw/rooms`，3s；语义缓存见 `ListCache`）。
    ///
    /// 放 `AppState` 的理由与 `covers` 相同：列表端点只拿到 `AppState`，
    /// 而且要跨请求共享——放 handler 里的 `static` 会让单测之间互相污染。
    pub nsfw_rooms_cache: Arc<
        crate::rooms_cache::RoomsCache<
            crate::rooms_cache::Page<vigilrec_sources::adapters::RoomSummary>,
        >,
    >,
    /// Stripchat 房间列表瞬时防抖（`/api/platforms/stripchat/rooms`，3s；语义缓存见 `ListCache`）。
    pub stripchat_rooms_cache: Arc<
        crate::rooms_cache::RoomsCache<
            crate::rooms_cache::Page<vigilrec_sources::adapters::stripchat::StripchatRoom>,
        >,
    >,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("started_ms", &self.started_ms)
            .field("has_repo", &self.repo.is_some())
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// 用配置存储装配（引擎用空实现）。
    pub fn new(store: Arc<ConfigStore>, fs: PathGuard) -> Self {
        let mut bus = EventBus::new(crate::events::EVENT_BUFFER_CAP);
        let _ = bus.publish(
            BusEvent::new(
                crate::events::EventLevel::Info,
                crate::events::NotifyCategory::System,
                "system.started",
                i64::try_from(now_wall_ms()).unwrap_or(0),
            )
            .with_detail("version", env!("CARGO_PKG_VERSION")),
        );
        let config = Arc::new(ConfigEditor::new(store));
        let alert = config.store().load_full().alert.clone();
        let notify = vigilrec_notify::NotifyHub::from_config(
            &alert,
            vigilrec_notify::Client::new(
                vigilrec_net::PlainClient::new() as Arc<dyn vigilrec_net::HttpClient>
            ),
        );
        let bus = Arc::new(Mutex::new(bus));
        // 通知中枢的应用内接收端：告警既发外部渠道，也进通知中心（18§7）。
        notify.attach_sink(crate::notify_bridge::NotifyBridge::new(bus.clone()).shared());
        let full = config.store().load_full();
        let profile = vigilrec_net::ClientProfile::browser(&full.net.browser_profile);
        // ECH 客户端池按腿各一份（base 带该腿代理）：Api 腿常态 ECH，CDN 腿只作
        // 竞速兜底。`net.ech_hosts` 为空 = 关闭 ECH，池为空。
        let ech = vigilrec_net::EchPool::from_net_config(&full.net, profile);
        let legs = Arc::new(
            vigilrec_net::LegRegistry::from_net_config(
                &full.net,
                profile,
                None,
                Some(ech.current()),
                vigilrec_net::HostLimiter::new(vigilrec_net::LimitConfig::from_net(
                    &full.net.limits,
                )),
            )
            .unwrap_or_else(|e| {
                // 配置非法时**不 panic**：HTTP 服务起不来会让用户连改配置的
                // 页面都打不开。留三腿全直连，等用户改完配置触发热加载。
                tracing::warn!("代理配置非法，三腿暂按直连：{e}");
                vigilrec_net::LegRegistry::new(
                    profile,
                    None,
                    Some(ech.current()),
                    vigilrec_net::HostLimiter::new(vigilrec_net::LimitConfig::from_net(
                        &full.net.limits,
                    )),
                )
            }),
        );
        let profile_name = full.net.browser_profile.clone();
        let lifecycle = Arc::new(Mutex::new(vigilrec_capture::LifecycleSet::from_config(
            &full,
        )));
        Self {
            update: crate::update_api::UpdateSlot::new(),
            fs_changes: Arc::new(Mutex::new(VecDeque::new())),
            readiness: Arc::new(default_readiness(&config, &lifecycle)),
            lifecycle,
            ech,
            notify,
            legs,
            exits: Arc::new(vigilrec_net::ExitTracker::new()),
            proxy_last: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            profile_name,
            config,
            bus,
            state_hub: Arc::new(Mutex::new(vigilrec_capture::StateHub::new())),
            auth: Arc::new(Mutex::new(Authenticator::disabled())),
            runtime: Arc::new(RuntimeRegistry::new()),
            fs: Arc::new(fs),
            control: Arc::new(NoopControl),
            post: Arc::new(NoopControl),
            repo: None,
            started_ms: i64::try_from(now_wall_ms()).unwrap_or(0),
            liveness: Arc::new(Liveness::new()),
            metrics: Arc::new(PipelineMetrics::new()),
            frame_version: AtomicU64::new(1),
            state_dir: PathBuf::from("./data/state"),
            secrets_dir: PathBuf::from("./data/secrets"),
            predictor: None,
            cdn: None,
            covers: Arc::new(crate::cover_cache::CoverCache::new()),
            nsfw_rooms_cache: Arc::new(crate::rooms_cache::RoomsCache::new()),
            stripchat_rooms_cache: Arc::new(crate::rooms_cache::RoomsCache::new()),
        }
    }

    /// 注入运行态/凭据目录与预测引擎（`/api/cache` 的数据来源）。
    #[must_use]
    pub fn with_cache_sources(
        mut self,
        state_dir: PathBuf,
        secrets_dir: PathBuf,
        predictor: Option<Arc<vigilrec_net::PredictionEngine>>,
        cdn: Option<Arc<vigilrec_net::CdnSelector>>,
    ) -> Self {
        self.state_dir = state_dir;
        self.secrets_dir = secrets_dir;
        // 旧版 `room_meta.json` 只做一次性迁移：读过即止，之后新数据只写 redb。
        self.runtime
            .import_legacy_meta(&self.state_dir.join("room_meta.json"));
        // 封面名字索引随状态目录懒加载：多彩按主播名复用鲍鱼半糖封面靠它。
        self.covers.load_name_index(&self.state_dir);
        self.predictor = predictor;
        self.cdn = cdn;
        self
    }

    // ------------------------------------------------------ 密钥表委托
    //
    // 密钥表在 `Engine` 里（`Arc<RwLock<MouflonKeys>>`），`AppState` 只经
    // `RoomControl` 接缝访问。不把 `Arc<RwLock<..>>` 直接塞进 `AppState` 的理由
    // 与 `predictor`/`cdn` 相反：那两个是**只读查询**（清缓存时归零），密钥表
    // 有「增 / 删 / 覆盖」三种写语义，接缝上多一个写入口就等于多一条绕过引擎
    // 的路径——引擎在录制时正是从同一把锁里读密钥的。

    /// 读密钥表快照。
    pub fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        self.control.mouflon_keys()
    }

    /// 写入/覆盖一条密钥。
    pub fn mouflon_insert(
        &self,
        pkey: &str,
        pdkey: Option<&str>,
        keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        self.control.mouflon_insert(pkey, pdkey, keystream)
    }

    /// 删一条密钥。
    pub fn mouflon_remove(&self, pkey: &str) -> Result<bool, ApiError> {
        self.control.mouflon_remove(pkey)
    }

    /// 立刻同步一次。
    pub async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        self.control.mouflon_sync().await
    }

    /// 鲍鱼子平台列表（委托录制引擎，见 `RoomControl::baoyu_platforms`）。
    pub async fn baoyu_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        self.control.baoyu_platforms().await
    }

    /// 鲍鱼子平台房间列表。
    pub async fn baoyu_rooms(
        &self,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        self.control.baoyu_rooms(plat_id, keyword).await
    }

    /// 鲍鱼强制登录。
    pub async fn baoyu_login(&self) -> Result<bool, ApiError> {
        self.control.baoyu_login().await
    }

    /// 鲍鱼游客登录（委托录制引擎，见 `RoomControl::baoyu_guest_login`）。
    pub async fn baoyu_guest_login(&self) -> Result<bool, ApiError> {
        self.control.baoyu_guest_login().await
    }

    /// 鲍鱼登录态快照（委托录制引擎，见 `RoomControl::baoyu_token_state`）。
    pub async fn baoyu_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        self.control.baoyu_token_state().await
    }

    /// Pandatv 强制账密登录。
    pub async fn pandatv_login(&self) -> Result<(), ApiError> {
        self.control.pandatv_login().await
    }

    /// Pandatv 登录态三态。
    pub async fn pandatv_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::pandatv::LoginState, ApiError> {
        self.control.pandatv_state().await
    }

    /// SOOP 强制账密登录（含官方复检）。
    pub async fn soop_login(
        &self,
    ) -> Result<vigilrec_sources::adapters::soop::LoginState, ApiError> {
        self.control.soop_login().await
    }

    /// SOOP 登录态两态+网络位。
    pub async fn soop_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::soop::LoginState, ApiError> {
        self.control.soop_state().await
    }

    /// SOOP 动态分类树（一级+二级，接口下发）。
    pub async fn soop_categories(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::soop::SoopCategoryTheme>, ApiError> {
        self.control.soop_categories().await
    }

    /// 多彩子平台列表（委托录制引擎，见 `RoomControl::duocai_platforms`）。
    pub async fn duocai_platforms(
        &self,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuSubPlatform>, ApiError> {
        self.control.duocai_platforms().await
    }

    /// 多彩子平台房间列表。
    pub async fn duocai_rooms(
        &self,
        plat_id: i64,
        keyword: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::baoyu::BaoyuRoom>, ApiError> {
        self.control.duocai_rooms(plat_id, keyword).await
    }

    /// 多彩强制登录。
    pub async fn duocai_login(&self) -> Result<bool, ApiError> {
        self.control.duocai_login().await
    }

    /// 多彩游客登录。
    pub async fn duocai_guest_login(&self) -> Result<bool, ApiError> {
        self.control.duocai_guest_login().await
    }

    /// 多彩登录态快照。
    pub async fn duocai_token_state(
        &self,
    ) -> Result<vigilrec_sources::adapters::baoyu::TokenState, ApiError> {
        self.control.duocai_token_state().await
    }

    /// BIGO 官网在线房间列表（委托录制引擎，见 `RoomControl::bigo_rooms`）。
    pub async fn bigo_rooms(
        &self,
        tab: &str,
    ) -> Result<Vec<vigilrec_sources::adapters::bigo::BigoRoom>, ApiError> {
        self.control.bigo_rooms(tab).await
    }

    /// 添加房间前的平台预校验（委托录制引擎，见 `RoomControl::precheck_room`）。
    pub async fn precheck_room(
        &self,
        platform: &str,
        url: &str,
    ) -> Result<crate::app::control::RoomPrecheck, ApiError> {
        self.control.precheck_room(platform, url).await
    }

    /// Stripchat 在线房间列表（委托录制引擎，见 `RoomControl::stripchat_rooms`）。
    pub async fn stripchat_rooms(
        &self,
        tab: &str,
        sort: &str,
        tag: &str,
        limit: u32,
        offset: u32,
    ) -> Result<
        (
            Vec<vigilrec_sources::adapters::stripchat::StripchatRoom>,
            u64,
        ),
        ApiError,
    > {
        self.control
            .stripchat_rooms(tab, sort, tag, limit, offset)
            .await
    }

    /// FC2 在线房间列表（委托录制引擎，见 `RoomControl::fc2_rooms`）。
    pub async fn fc2_rooms(
        &self,
        tab: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::fc2::Fc2Room>, u64), ApiError> {
        self.control.fc2_rooms(tab, limit, offset).await
    }

    /// 通用在线房间列表（委托录制引擎，见 `RoomControl::nsfw_rooms`）。
    pub async fn nsfw_rooms(
        &self,
        platform: &str,
        tab: &str,
        region: &str,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<vigilrec_sources::adapters::RoomSummary>, u64), ApiError> {
        self.control
            .nsfw_rooms(platform, tab, region, limit, offset)
            .await
    }

    /// 换录制引擎。
    #[must_use]
    pub fn with_control(mut self, control: Arc<dyn RoomControl>) -> Self {
        self.control = control;
        self
    }

    /// 换后处理。
    #[must_use]
    pub fn with_post(mut self, post: Arc<dyn PostControl>) -> Self {
        self.post = post;
        self
    }

    /// 换通知中枢（装配层可注入带真实 `NetClient` 的实例）。
    #[must_use]
    pub fn with_notify(mut self, notify: Arc<vigilrec_notify::NotifyHub>) -> Self {
        // 换中枢时把应用内接收端重新挂上——否则注入的新 hub 只发外部渠道，
        // 通知中心会突然变空（用户看到的是「告警没了」而不是「换了 hub」）。
        notify.attach_sink(crate::notify_bridge::NotifyBridge::new(self.bus.clone()).shared());
        self.notify = notify;
        self
    }

    /// 接状态库。
    #[must_use]
    pub fn with_repo(mut self, repo: Arc<vigilrec_state::repo::Repo>) -> Self {
        // 房间元数据以 redb `rooms` 表为唯一本地来源：接入时先把表读进内存缓存，
        // 列表首屏即可显示主播名/标题/封面，不必等本轮探测。
        self.runtime.attach_repo(repo.clone());
        self.repo = Some(repo);
        self
    }

    /// 注入与录制引擎共享的房间状态总线（SSE 状态订阅的唯一来源）。
    #[must_use]
    pub fn with_state_hub(mut self, hub: Arc<Mutex<vigilrec_capture::StateHub>>) -> Self {
        self.state_hub = hub;
        self
    }

    /// 换运行态注册表（装配层需要与录制引擎共享同一份）。
    ///
    /// 引擎写、HTTP 读。不共享的话录制在跑而面板全是 `Idle`，用户只能靠
    /// 磁盘上多出来的文件判断录没录。
    #[must_use]
    pub fn with_runtime(mut self, runtime: Arc<RuntimeRegistry>) -> Self {
        self.runtime = runtime;
        self
    }

    /// 换指标账本（装配层需要与录制引擎共享同一份）。
    ///
    /// 引擎累加、`/metrics` 与 `/api/stats` 读。各持一份会让「录制在跑但
    /// `recorder_bytes_total` 一直是 0」，`RoomStuckRecording` 告警天天响。
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<PipelineMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// 换就绪探针集合。
    ///
    /// 默认集里只有 `config` 与 `disk`（`default_readiness`）。`db` 探针**不能**
    /// 放进默认集：纯 API 模式（没接 `Repo`）下它会永久失败，`/readyz` 永远 503，
    /// 容器编排会一直重启一个其实健康的实例。所以由装配层在拿到 `Repo` 之后追加。
    #[must_use]
    pub fn with_readiness(mut self, readiness: Readiness) -> Self {
        self.readiness = Arc::new(readiness);
        self
    }

    /// 换域磁盘生命周期总控。
    ///
    /// 装配层必须注入与调度器共享的同一份：调度器按它判「域满盘停录」，
    /// 接入层按它探盘/出快照。各持一份会让面板显示还有空间、调度器却已经停录。
    #[must_use]
    pub fn with_lifecycle(mut self, lifecycle: Arc<Mutex<vigilrec_capture::LifecycleSet>>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// 换鉴权器。
    #[must_use]
    pub fn with_auth(mut self, auth: Authenticator) -> Self {
        self.auth = Arc::new(Mutex::new(auth));
        self
    }

    /// 挂载事件/通知落盘（`data/state/events.jsonl` / `data/state/notifications.json`）。
    ///
    /// 必须在开始对外服务前调用：会把「本次启动期已产生的事件」接到历史之后，
    /// 并载回未读数与已读态。失败只降级为纯内存，不影响启动。
    pub fn enable_event_persistence(&self, state_dir: &std::path::Path) {
        self.bus.lock().attach_persistence(state_dir);
    }

    /// 取下一个帧版本。
    pub fn next_frame_version(&self) -> u64 {
        self.frame_version.fetch_add(1, Ordering::SeqCst)
    }

    /// 记录一次文件变更，供 SSE `fs-change` 帧消费。
    ///
    /// 队列有上限：文件改动风暴时丢弃最旧的，避免 SSE 连接长期断开后一次性
    /// 吐出几千条变更把浏览器打死。
    pub fn publish_fs_change(&self, path: PathBuf, kind: ChangeKind) {
        let now = i64::try_from(now_wall_ms()).unwrap_or(0);
        let mut q = self.fs_changes.lock();
        if q.len() >= crate::fs_watch::MAX_PENDING_PATHS {
            q.pop_front();
        }
        q.push_back(FsChange {
            path,
            kind,
            class: "config".into(),
            first_seen_ms: now,
            last_seen_ms: now,
            repeats: 1,
        });
    }

    /// 取走待推送的文件变更（每条只推一次）。
    pub fn drain_fs_changes(&self) -> Vec<FsChange> {
        let mut q = self.fs_changes.lock();
        q.drain(..).collect()
    }

    /// 状态库，未接入时 503。
    pub fn repo(&self) -> ApiResult<&Arc<vigilrec_state::repo::Repo>> {
        self.repo
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("状态库"))
    }
}

impl AppState {
    /// 从磁盘重读配置并跑完整的热重载链（L0-7）。
    ///
    /// 这条路径专供**文件监听**：用户手改 `config.yml` 时走它，与走 HTTP 的三条
    /// 写入口（`PUT /api/config`、单字段更新、`PUT /api/raw-config`）等价——
    /// 都要经过 [`ConfigEditor`]、都要推进版本号、都要重载通知/代理/域水位。
    ///
    /// 三件事必须绑在一起，少一件就会出问题：
    ///
    /// - 只 `store.swap` 不推版本号 → 前端乐观锁永远 409（它拿的 `version` 不前进）。
    /// - 推了版本号但不重载代理 → 改了 `net.proxies` 却还在用旧出口，且用户以为生效了。
    /// - 不重载域水位 → 改了 `profiles.*.disk_watermark` 要等重启才按新阈值停录。
    ///
    /// 内容与当前快照相同时直接返回 `changed: false`：程序自己 `save()` 触发的
    /// 那次回调必然走到这里，不提前返回就会「保存→监听→再保存」无限循环。
    pub fn reload_from_disk(
        &self,
    ) -> Result<crate::state::UpdateOutcome, crate::state::UpdateError> {
        let out = self.config.replace_from_disk()?;
        if !out.changed {
            return Ok(out);
        }
        let _ = reload_notify(self);
        // 代理重建失败不该回滚配置：配置本身已经合法（validate 过了），失败的是
        // 建连（比如新代理地址不可解析）。把配置退回旧值会让用户「改完保存成功
        // 但刷新后变回去」，比代理暂时不通更难排查。
        if let Err(e) = reload_proxy(self) {
            tracing::warn!(error = %e, "配置热重载：代理三腿重建失败，继续使用旧出口");
        }
        // 手改 `net.ech_hosts` / `net.browser_profile` 也要热生效（下一次探测起）。
        reload_ech(self);
        reload_lifecycle(self);
        // 房间清单一律以配置为权威：热重载后同步进 redb `rooms` 表，
        // 但不覆盖表里已有的主播名/标题/封面/上次状态与统计。
        if let Some(repo) = &self.repo {
            let cfg = self.config.store().load_full();
            if let Err(e) = repo.sync_rooms(&cfg.rooms, vigilrec_config::clock::wall_ms()) {
                tracing::warn!(error = %e, "热重载同步房间元数据表失败");
            }
        }
        Ok(out)
    }

    /// 把事件交给通知中枢（后台执行，不阻塞请求）。
    ///
    /// `notify` 内部会做过滤/去重/扇出/重试，最坏情况要等 8s 超时 ×2 次重试。
    /// 在请求处理器里 await 会让「探测代理」这种诊断端点卡十几秒。
    pub fn spawn_notify(&self, ev: vigilrec_notify::Event) {
        let hub = self.notify.clone();
        let ts = ev.ts;
        vigilrec_task::TaskSet::process_global().spawn("notify-dispatch", async move {
            hub.notify(&ev, ts).await;
        });
    }

    /// 记录某腿最近一次探测结果（PX-6）。
    pub fn record_last_probe(
        &self,
        leg: vigilrec_net::ProxyLeg,
        outcome: crate::proxy_api::LastProbe,
    ) {
        self.proxy_last
            .lock()
            .insert(leg.as_str().to_string(), outcome);
    }

    /// 读某腿最近一次探测结果（`/api/proxy/status`）。
    pub fn last_probe(&self, leg: vigilrec_net::ProxyLeg) -> Option<crate::proxy_api::LastProbe> {
        self.proxy_last.lock().get(leg.as_str()).cloned()
    }
}
