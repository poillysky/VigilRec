//! 装配：把配置变成一棵活的依赖树。
//!
//! ## 顺序为什么是固定的
//!
//! 每一步都依赖前一步的产物，换序会立刻炸：
//!
//! 1. `ConfigStore` —— 一切配置的唯一来源。`httpd::AppState` 也建在它上面，
//!    所以必须最先有。
//! 2. `Layout` —— 由 `output` 段推导路径。`Repo` 的库文件落在 `layout.state_db()`，
//!    所以先 Layout 后 Repo。
//! 3. `PathGuard` —— 前端文件浏览的白名单根目录，取 `staging` / `archive` / `data`。
//!    必须先于 `AppState`：`AppState::new` 直接吃它。
//! 4. `AppState` —— 内部自己建总线、通知中心、代理三腿、指标、运行态。
//! 5. `Engine` —— 需要 `AppState` 的 runtime / metrics / notify / legs / bus，
//!    以及独立的 `Repo` / `PostService`。**引擎与 HTTP 必须共享 runtime 与 metrics**，
//!    否则「录制在跑而面板全是 Idle」、`recorder_bytes_total` 永远 0。
//! 6. 回填 —— `AppState::with_control/with_post/with_repo` 把引擎挂上去。
//!    `AppState` 是不可变的（字段不是 `Option`），只能靠 `with_*` 重建。
//!
//! ## 为什么不在这里 `axum::serve`
//!
//! `serve` 要处理监听失败（端口被占）与优雅关闭（等正在写的分片落盘），
//! 那是 `lifecycle.rs` 的职责；`wiring` 只负责「把东西造出来」，
//! 造完交给 [`crate::serve`]。

use std::sync::Arc;

use parking_lot::Mutex;
use vigilrec_config::store::ConfigStore;
use vigilrec_config::validate::ValidateError;
use vigilrec_config::Config;
use vigilrec_httpd::{AppState, PathGuard};
use vigilrec_post::{PostService, ServiceEnv};
use vigilrec_state::{Layout, Repo};

use crate::engine::{Engine, EngineParts};

/// 装配失败。
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("配置存储初始化失败：{0}")]
    Store(String),
    #[error("状态库打开失败（{path}）：{source}")]
    Repo {
        path: String,
        #[source]
        source: vigilrec_state::StoreError,
    },
    #[error("后处理服务初始化失败：{0}")]
    Post(String),
    #[error("配置不合法：{0}")]
    Config(#[from] ValidateError),
}

/// CDN 选路状态的落盘文件名（相对 `data/`）。
const CDN_STATE_FILE: &str = "cdn_selector.json";

/// CDN 选路状态落盘守卫。
///
/// `CdnSelector::export_state` 是整存整取：退出时写一次即可跨进程累积。守卫挂在
/// `Wired` 上，所有装配入口都经过 `build_with`，不会漏掉某条关闭路径。
struct CdnStateGuard {
    selector: Arc<vigilrec_net::CdnSelector>,
    path: std::path::PathBuf,
}

impl CdnStateGuard {
    fn export(&self) {
        // 清缓存后 selector 已 reset 为空：不要用空 JSON 把刚删掉的缓存文件又写回来。
        if self.selector.is_empty() {
            let _ = std::fs::remove_file(&self.path);
            return;
        }
        if let Some(parent) = self.path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(path = %parent.display(), error = %e, "CDN 选路状态目录创建失败");
                return;
            }
        }
        // 临时文件 + rename：关闭过程中被打断也不会留下半份 JSON。
        let tmp = self.path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, self.selector.export_state()) {
            tracing::warn!(path = %tmp.display(), error = %e, "CDN 选路状态写盘失败");
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            tracing::warn!(path = %self.path.display(), error = %e, "CDN 选路状态替换失败");
        }
    }
}

impl Drop for CdnStateGuard {
    fn drop(&mut self) {
        self.export();
    }
}

/// 装配完成的整棵树。
pub struct Wired {
    pub store: Arc<ConfigStore>,
    pub layout: Layout,
    pub repo: Arc<Repo>,
    pub state: Arc<AppState>,
    pub engine: Arc<Engine>,
    pub scheduler: Arc<crate::orchestrator::Scheduler>,
    pub post: Arc<PostService>,
    /// 在线预测引擎（L2-15）。挂在 `data/ml/` 下，样本与模型都随数据目录迁移。
    pub predictor: Arc<vigilrec_net::PredictionEngine>,
    /// 开播规律学习器（L2-15 的 schedule 侧特征来源）。
    pub schedule: Arc<vigilrec_capture::ModelSchedule>,
    /// 转推服务（L7-9）：`relay.enabled` 为假时也构造，只是不绑端口。
    pub relay: Arc<crate::relay::RelayService>,
    /// 配置文件监听（L0-7）：手改 `config.yml` 后热重载。
    ///
    /// **必须一直持有**：`ConfigWatcher` 的 `Drop` 会停掉 `notify` 的后台线程，
    /// 装配完就丢等于没接。监听失败（inotify 配额耗尽、文件所在目录不可读）时
    /// 为 `None`，此时退化成「只能走 HTTP 改配置」，不影响启动。
    pub watcher: Option<vigilrec_config::watch::ConfigWatcher>,
    /// CDN 选路状态落盘守卫（`Drop` 时调用 `CdnSelector::export_state`）。
    /// 业务路径不读它，靠生命周期触发写盘；测试从同模块读取校验。
    #[allow(dead_code)]
    cdn_state: CdnStateGuard,
}

impl std::fmt::Debug for Wired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wired")
            .field("staging", &self.layout.staging())
            .field("archive", &self.layout.archive())
            .field("state_db", &self.layout.state_db())
            .finish_non_exhaustive()
    }
}

/// 装配。
///
/// `config_path` 只用于 `ConfigStore`（`PUT /api/config` 要写回同一个文件）；
/// 真正的配置内容已经由 `main` 读好传进来，避免「读两遍、中间被人改过」。
pub fn build(config_path: impl Into<std::path::PathBuf>, cfg: Config) -> Result<Wired, WireError> {
    build_with(
        config_path,
        cfg,
        std::path::PathBuf::from(vigilrec_state::DEFAULT_DATA_DIR),
    )
}

/// 同 [`build`]，但指定数据目录。
///
/// `data/` 默认是 `./data`（`DEFAULT_DATA_DIR`，与 `scripts/` 和 `docs/` 的约定一致），
/// 运维上要挪盘时用这个入口；测试里也必须用它——`./data/VigilRec.redb` 是进程级
/// 独占锁，同一台机器上并行跑两个实例（或两个测试）会直接报
/// 「Database already open. Cannot acquire lock.」。
pub fn build_with(
    config_path: impl Into<std::path::PathBuf>,
    cfg: Config,
    data_dir: std::path::PathBuf,
) -> Result<Wired, WireError> {
    let store = Arc::new(ConfigStore::from_config(config_path, cfg).tap_validate()?);

    // 布局：所有路径都从这里推导，后续一律用 `layout` 而不是自己拼。
    let cfg_now = store.load_full();
    let layout = Layout::from_config(&cfg_now).with_data_dir(data_dir.clone());

    // 状态库：`data/VigilRec.redb`。目录不存在时 redb 自己会建文件但不会建目录。
    if let Some(parent) = layout.state_db().parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| WireError::Store(format!("创建数据目录失败 {}: {e}", parent.display())))?;
    }
    let repo = Repo::open(layout.state_db()).map_err(|source| WireError::Repo {
        path: layout.state_db().display().to_string(),
        source,
    })?;
    // 启动路径显式跑一次 schema 迁移：旧库（v1 成品记录缺 suspect 镜像字段）
    // 在这里被补齐，后续 reconcile / HTTP 读到的就都是新版本结构。
    repo.store().migrate().map_err(|source| WireError::Repo {
        path: layout.state_db().display().to_string(),
        source,
    })?;
    let repo = Arc::new(repo);
    // 房间清单以 config.yml 为权威；启动时同步进 redb `rooms` 表（只更新配置
    // 派生字段，主播名/标题/封面/上次状态等本地数据保留）。
    if let Err(e) = repo.sync_rooms(&cfg_now.rooms, vigilrec_config::clock::wall_ms()) {
        tracing::warn!(error = %e, "启动同步房间元数据表失败");
    }

    // 文件浏览白名单：只放这几个根，前端 `..` 也跳不出去。`damaged` 与 staging
    // 同级、不再是 staging 的子目录，单独加一个根，否则异常产物在文件页不可见。
    // 再加 staging 的父目录（媒体根）：平台「存储根目录」下拉要列举真实文件夹，
    // 候选根必须能被 `/api/fs/list` 读到，否则前端只能让用户手填路径。
    let mut fs_roots: Vec<std::path::PathBuf> = Vec::new();
    // 多 staging 根：每个根、它的父目录（媒体根）、它的 damaged 同级目录都要放行。
    for root in layout.staging_roots() {
        for p in [
            root.clone(),
            layout.damaged_of(root),
            root.parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default(),
        ] {
            if !p.as_os_str().is_empty() && !fs_roots.contains(&p) {
                fs_roots.push(p);
            }
        }
    }
    for p in [
        layout.archive().to_path_buf(),
        layout.damaged().to_path_buf(),
        layout.data_dir().to_path_buf(),
    ] {
        if !fs_roots.contains(&p) {
            fs_roots.push(p);
        }
    }
    let fs = PathGuard::new(fs_roots);

    // 先建一个「裸」状态，只为拿到它内部的 `ConfigEditor`——`default_readiness`
    // 需要它来注册 `config`/`disk` 两个默认探针。随后用 `with_*` 重建，
    // 把 `Repo` 与补齐的探针挂上去（`AppState` 字段不是 `Option`，只能这样接）。
    let base = AppState::new(store.clone(), fs);
    // 事件流水与通知落盘：重启后日志页与未读数不消失。`AppState::new` 里已经发过
    // `system.started`，attach 会把它接到历史之后并保持 `seq` 单调。
    base.enable_event_persistence(&layout.state_dir());
    // 鉴权：启动时从 `data/secrets/auth_pass` 载回访问密码。文件不存在 → disabled（开箱即用
    // 不拦）；存在 → enabled + 载入密码（重启后"登录保护"仍在）。用 `with_auth`
    // 注入，替换 `AppState::new` 里默认的 `disabled()`。
    let mut auth =
        vigilrec_httpd::Authenticator::load_from(&layout.secrets_dir().join("auth_pass"));
    // 会话一并落盘：重启（升级/改配置）后已登录的浏览器不必重新输密码。
    auth.load_sessions_from(
        &layout.secrets_dir().join("auth_sessions"),
        vigilrec_config::clock::wall_ms(),
    );
    let base = base.with_auth(auth);

    // 域磁盘生命周期（12§9.1）：一域一实例。必须在 `AppState` 之前建好并注入，
    // 否则 `default_readiness` 里的 `disk` 探针拿不到域根，只能退回整机口径。
    // 与调度器共享同一份：调度器按它判「域满盘停录」，接入层按它探盘出快照。
    let lifecycle = base.lifecycle.clone();

    // 就绪探针：默认集（config/disk）之上追加 `db`。
    // `db` 不能进默认集——纯 API 模式下 `Repo` 不存在，`/readyz` 会永久 503，
    // 容器编排会一直重启一个其实健康的实例。
    let mut readiness = vigilrec_httpd::default_readiness(&base.config, &lifecycle);
    {
        let repo = repo.clone();
        readiness.register("db", move || {
            repo.room_count()
                .map(|_| ())
                .map_err(|e| format!("状态库不可读：{e}"))
        });
    }
    {
        // 录制与后处理都依赖 ffmpeg/ffprobe；缺失时进程能起但所有房间都会失败，
        // 用 `/readyz` 提前暴露（`/healthz` 仍只判存活，方便编排区分排障）。
        let store_probe = store.clone();
        readiness.register("ffmpeg", move || {
            let cfg = store_probe.load_full();
            if !tool_available(&cfg.recorder.ffmpeg_path) {
                return Err(format!(
                    "找不到 ffmpeg：{}（检查 PATH 或配置 update.tools_dir / recorder.ffmpeg_path）",
                    cfg.recorder.ffmpeg_path
                ));
            }
            if !tool_available(&cfg.recorder.ffprobe_path) {
                return Err(format!(
                    "找不到 ffprobe：{}（检查 PATH 或配置 update.tools_dir / recorder.ffprobe_path）",
                    cfg.recorder.ffprobe_path
                ));
            }
            Ok(())
        });
    }
    if !tool_available(&cfg_now.recorder.ffmpeg_path) {
        tracing::warn!(
            ffmpeg = %cfg_now.recorder.ffmpeg_path,
            ffprobe = %cfg_now.recorder.ffprobe_path,
            "未找到 ffmpeg/ffprobe，录制将无法启动；请安装到 PATH 或运行 scripts/fetch-ffmpeg.sh"
        );
    }
    // StateHub 是房间实时状态的唯一权威：引擎写、httpd 的 SSE 订阅读，必须同一份。
    let state_hub = Arc::new(Mutex::new(vigilrec_capture::StateHub::new()));
    let state = Arc::new(
        base.with_repo(repo.clone())
            .with_readiness(readiness)
            .with_state_hub(state_hub.clone()),
    );

    // 后处理服务：meta 落在 `data/meta`，模块目录是 `modules`（相对可执行文件）。
    //
    // 必须在 `AppState` 之后建：通知桥接要拿 `legs` 的 HTTP 客户端（走代理分腿
    // 与限流），而那在 `AppState` 里。`post` 本身只被 `Engine` 与 `Wired` 用，
    // 挪后不影响别处。
    let post = Arc::new(build_post(
        &cfg_now,
        &layout.state_dir(),
        &layout.secrets_dir(),
        store.clone(),
        vigilrec_notify::Client::new(state.legs.client(vigilrec_net::ProxyLeg::Api)),
        vigilrec_notify::Client::new(state.legs.client(vigilrec_net::ProxyLeg::Upload)),
    ));
    // MOUFLON 密钥表：内置 4 条打底，Worker 同步补缺（`Engine::sync_mouflon_keys`）。
    // 由装配层建一次并共享给引擎——每次 `record_hls` 现建一张只会得到内置 4 条。
    let mouflon = Arc::new(parking_lot::RwLock::new(vigilrec_capture::initial_keys()));
    // 在线预测引擎（L2-15）：样本与模型都落 `data/ml/`。
    //
    // 时区用 `local_offset_secs()` 而不是 0：时段特征按本地小时算，容器里 `TZ`
    // 常是 UTC，用 0 会把晚高峰学成 UTC 11 点，模型与直方图一起错。
    let tz_offset = vigilrec_config::obs::local_offset_secs();
    let predictor = Arc::new(vigilrec_net::PredictionEngine::open(
        layout.state_dir().join("ml"),
        tz_offset,
    ));
    // 开播规律学习器：直方图即时可用（不依赖模型），挂上引擎后开始投喂样本。
    let schedule = Arc::new(vigilrec_capture::ModelSchedule::new());
    schedule.set_tz_offset(tz_offset);
    schedule.set_predictor(predictor.clone());
    // CDN 选路器（L2-14/L2-15）：初始为空，主机清单由适配器在用到时注册
    // （TLD 集合是平台知识，写在 adapter 里；放在装配层等于把平台细节上浮）。
    // 空表时 `select` 按调用方给的顺序返回，与参考实现的固定顺序一致。
    let cdn = Arc::new(vigilrec_net::CdnSelector::new());
    cdn.set_tz_offset(tz_offset);
    cdn.set_predictor(predictor.clone());
    // L2-14：启动时把上次进程累积的评分读回来；坏 JSON 由 `import_state` 静默忽略。
    let cdn_state_path = layout.state_dir().join(CDN_STATE_FILE);
    match std::fs::read_to_string(&cdn_state_path) {
        Ok(json) => {
            cdn.import_state(&json);
            tracing::debug!(path = %cdn_state_path.display(), "CDN 选路状态已载入");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(path = %cdn_state_path.display(), error = %e, "CDN 选路状态读取失败，使用空账");
        }
    }

    // 平台插件：内置 14 份 1.0.0 清单 + data/platforms 本地版本（含 WASM），
    // 与 Engine 共享同一个 AdapterRegistry（更新后热替换，不重启）。
    let platforms_dir = layout.data_dir().join("platforms");
    let sidecar_dir = store
        .path()
        .parent()
        .map(|d| d.join(vigilrec_sources::sidecar::SIDECAR_DIR))
        .unwrap_or_else(|| std::path::PathBuf::from(vigilrec_sources::sidecar::SIDECAR_DIR));
    let plugins = vigilrec_sources::plugin::PluginManager::load(platforms_dir, Some(sidecar_dir));
    vigilrec_sources::plugin::install_global(&plugins);

    let engine = Engine::new(EngineParts {
        store: store.clone(),
        repo: repo.clone(),
        layout: layout.clone(),
        runtime: state.runtime.clone(),
        metrics: state.metrics.clone(),
        notify: state.notify.clone(),
        legs: state.legs.clone(),
        bus: state.bus.clone(),
        state_hub: state_hub.clone(),
        post: post.clone(),
        mouflon,
        cdn: Some(cdn.clone()),
        ech: state.ech.clone(),
        adapters: Some(plugins.registry()),
    });
    // 引擎持有同一份引用：开播成功时由 `run_room` 记一次规律样本。
    engine.attach_predictor(predictor.clone(), schedule.clone());
    let state = Arc::new(
        Arc::try_unwrap(state)
            .map_err(|_| WireError::Post("AppState 在装配期被意外共享".to_string()))?
            .with_control(engine.clone())
            .with_platform(engine.clone())
            .with_post(engine.clone())
            .with_plugins(plugins.clone())
            // `/api/cache` 需要数据目录与预测引擎：清缓存时同步清内存模型，
            // 只删文件会让「样本 0 条但预测照旧」。
            .with_cache_sources(
                layout.state_dir(),
                layout.secrets_dir(),
                Some(predictor.clone()),
                Some(cdn.clone()),
            ),
    );
    // 编排器只依赖引擎（探测/开录/取消）与配置（房间清单），不碰 HTTP 层。
    let scheduler = crate::orchestrator::Scheduler::new(
        engine.clone(),
        &cfg_now,
        lifecycle.clone(),
        state.liveness.clone(),
    );
    // 转推服务：取流计划复用引擎的探测+解析（同一条路，避免「转推能播、
    // 录制录不到」这种两边判定不一致）；ffmpeg 路径跟录制共用同一个配置。
    let relay = crate::relay::RelayService::new(
        crate::relay::EnginePlans::new(engine.clone()),
        state.legs.client(vigilrec_net::ProxyLeg::Api),
    );
    relay.set_ffmpeg(cfg_now.recorder.ffmpeg_path.clone());
    relay.set_work_dir(crate::relay::work_dir(&layout.state_dir()));

    // 配置文件监听（L0-7）：手改 `config.yml` 也要生效。
    //
    // 回调跑在 `notify` 的**独立线程**上，不是 tokio 运行时里：`reload_from_disk`
    // 是纯同步的（读文件、校验、换快照、重建代理腿），所以直接在这里调没问题；
    // 反过来说，若哪天它变成 async，就不能这么接了。
    //
    // 监听失败只降级不阻断启动：inotify 配额（`fs.inotify.max_user_watches`）在
    // 容器里常被压到很小，为此让整个进程起不来是本末倒置——退化成「只能走 HTTP
    // 改配置」仍然可用，只是手改文件要重启。
    let watcher = match vigilrec_config::watch::ConfigWatcher::spawn(store.path(), {
        let state = state.clone();
        move || match state.reload_from_disk() {
            Ok(out) if out.changed => {
                tracing::info!(version = out.version, "配置文件已变更，热重载完成");
            }
            // 未变更 = 程序自己 `save()` 触发的那次回声，正常路径，不记日志。
            Ok(_) => {}
            Err(e) => {
                // 手改文件写错了（YAML 缩进、枚举拼错）概率远高于走接口；
                // 此时旧快照还在用，服务不受影响，只需让人看见哪里错了。
                tracing::warn!(error = %e, "配置文件已变更但无法应用，继续使用旧配置");
            }
        }
    }) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(error = %e, "配置文件监听启动失败，手改 config.yml 需重启生效");
            None
        }
    };

    Ok(Wired {
        store,
        layout,
        repo,
        state,
        engine,
        scheduler,
        post,
        predictor,
        schedule,
        relay,
        watcher,
        cdn_state: CdnStateGuard {
            selector: cdn.clone(),
            path: cdn_state_path,
        },
    })
}

/// 命令是否可用：显式路径判 `is_file`，裸命令名沿 `PATH` 查找。
fn tool_available(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = std::path::Path::new(trimmed);
    let has_sep = trimmed.contains('/') || trimmed.contains('\\');
    if path.is_absolute() || has_sep {
        return path.is_file();
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        if dir.join(trimmed).is_file() || dir.join(format!("{trimmed}.exe")).is_file() {
            return true;
        }
    }
    false
}

/// 构造后处理服务。
///
/// 通知接缝只在**配了东西**时才注入：`alert.channels` 里没有 discord/telegram、
/// 且 `mtproto` 也没启用时传 `None`，两个通知节点退化成 `Skipped`——这与
/// 「配了但发送失败」是两种语义，不该混成一种。
fn build_post(
    cfg: &Config,
    state_dir: &std::path::Path,
    secrets_dir: &std::path::Path,
    store: Arc<ConfigStore>,
    client: vigilrec_notify::Client,
    upload_client: vigilrec_notify::Client,
) -> PostService {
    // 二进制旁（裸机部署）优先；容器里二进制在 /usr/local/bin 而模块常挂在
    // 工作目录 `/app/modules`，找不到时回落到 cwd/modules。
    let exe_modules = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("modules")));
    let modules_dir = match exe_modules {
        Some(d) if d.is_dir() => d,
        other => {
            let cwd_modules = std::path::PathBuf::from("modules");
            if cwd_modules.is_dir() {
                cwd_modules
            } else {
                other.unwrap_or_else(|| std::path::PathBuf::from("modules"))
            }
        }
    };
    // meta 与状态库同根：后处理进度落在 `data/state/meta/` 下，与
    // `data/state/VigilRec.redb` 平级，备份/迁移时整目录搬走即可。
    let meta_root = state_dir.join("meta");
    let mut env = ServiceEnv::new(meta_root, modules_dir)
        .with_tools(
            cfg.recorder.ffmpeg_path.clone(),
            cfg.recorder.ffprobe_path.clone(),
        )
        .with_max_permits(cfg.post.workers.max(1) as usize);
    let has_artifact_channel = cfg.alert.channels.iter().any(|c| {
        matches!(
            vigilrec_notify::ChannelKind::parse(&c.kind),
            Some(vigilrec_notify::ChannelKind::Discord | vigilrec_notify::ChannelKind::Telegram)
        )
    });
    if has_artifact_channel {
        env = env.with_notifier(crate::notify_bridge::ArtifactNotifier::new(
            store,
            secrets_dir.to_path_buf(),
            client,
            upload_client,
        ));
    }
    PostService::new(env)
}

/// `ConfigStore::from_config` 不做校验，这里补一次。
trait TapValidate {
    fn tap_validate(self) -> Result<ConfigStore, WireError>;
}

impl TapValidate for ConfigStore {
    fn tap_validate(self) -> Result<ConfigStore, WireError> {
        self.load_full().validate()?;
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn temp_cfg() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.normalize();
        cfg.output.staging = dir.path().join("staging").display().to_string();
        cfg.output.archive = dir.path().join("archive").display().to_string();
        (dir, cfg)
    }

    fn build_temp(dir: &tempfile::TempDir, cfg: Config) -> Result<Wired, WireError> {
        build_with(dir.path().join("config.yml"), cfg, dir.path().join("data"))
    }

    #[test]
    fn notifier_is_injected_only_when_a_channel_is_configured() {
        // 两次装配必须用各自的临时目录：`data/VigilRec.redb` 是进程级独占锁，
        // 同一个目录开第二次会报「Database already open」。
        let (dir_a, cfg_a) = temp_cfg();
        let wired = build_temp(&dir_a, cfg_a).unwrap();
        assert!(
            wired.post.env().notifier.is_none(),
            "没配渠道就不该注入，否则通知节点会从 Skipped 变成 Error"
        );

        let (dir_b, mut cfg_b) = temp_cfg();
        cfg_b.alert.channels.push(vigilrec_config::AlertChannel {
            kind: "telegram".to_string(),
            url: "https://api.telegram.org/bot1:FAKE/sendMessage".to_string(),
            extra: "-100123".to_string(),
        });
        let wired = build_temp(&dir_b, cfg_b).unwrap();
        assert!(
            wired.post.env().notifier.is_some(),
            "配了 telegram 就该注入投递器"
        );
    }

    #[test]
    fn build_wires_every_seam() {
        let (dir, cfg) = temp_cfg();
        let wired = build_temp(&dir, cfg).unwrap();
        assert!(wired.layout.state_db().exists(), "状态库文件应已创建");
        assert!(wired.engine.running_rooms() == 0);
    }

    /// L2-14：CDN 选路状态必须跨进程重启累积。
    #[test]
    fn cdn_selector_state_survives_restart() {
        let (dir_a, cfg_a) = temp_cfg();
        let state_file_a = dir_a.path().join("data").join("state").join(CDN_STATE_FILE);
        let exported;
        {
            let wired = build_temp(&dir_a, cfg_a).unwrap();
            let cdn = &wired.cdn_state.selector;
            cdn.update_hosts(vec!["a".into(), "b".into()]);
            for _ in 0..5 {
                cdn.record("a", 120, 1_000_000);
            }
            for _ in 0..3 {
                cdn.record_playlist_failure("b", 1_000_000);
            }
            cdn.probe("a", 90);
            exported = cdn.export_state();
            // 用真实 Drop 路径验证导出文件确实落下（不依赖手动写）。
            drop(wired);
        }
        assert!(state_file_a.exists(), "Wired drop 必须导出 CDN 选路状态");
        // 字节序不比：状态里的 hosts/stats 走 HashMap，序列化顺序不保证稳定。
        // 具体内容由下面的 import → snapshot 断言覆盖。
        assert!(
            std::fs::read_to_string(&state_file_a).unwrap().len() > 100,
            "导出文件必须含实体状态"
        );

        // 第二个装配用独立目录：redb 的 data/VigilRec.redb 是进程级独占锁，
        // 同一目录开第二次会报「Database already open」（见 build_wires_every_seam 注释）。
        // 把上次的导出内容放进新目录，验证启动 import 路径。
        let (dir_b, cfg_b) = temp_cfg();
        let state_file_b = dir_b.path().join("data").join("state").join(CDN_STATE_FILE);
        std::fs::create_dir_all(state_file_b.parent().unwrap()).unwrap();
        std::fs::write(&state_file_b, &exported).unwrap();
        let wired = build_temp(&dir_b, cfg_b).unwrap();
        let cdn = &wired.cdn_state.selector;
        assert_eq!(cdn.hosts(), vec!["a".to_string(), "b".to_string()]);
        let snap = cdn.snapshot(1_000_000);
        let a = snap.iter().find(|x| x.host == "a").unwrap();
        assert_eq!(a.global_samples, 5);
        assert!((a.global_ewma - 120.0).abs() < 1e-9);
        let b = snap.iter().find(|x| x.host == "b").unwrap();
        assert!(
            b.playlist_cooldown_until > 1_000_000,
            "playlist 惩罚也要跨重启保留"
        );
    }

    #[test]
    fn engine_shares_runtime_and_metrics_with_http() {
        let (dir, cfg) = temp_cfg();
        let wired = build_temp(&dir, cfg).unwrap();
        // 同一份运行态：引擎写、HTTP 读。引擎拿的是 `state.runtime.clone()`，
        // 所以引擎侧的写入必须立刻在 HTTP 侧可见。
        wired.state.runtime.set(
            "r1",
            vigilrec_httpd::RoomRuntimeView {
                state: vigilrec_contract::RoomPhase::Recording,
                ..Default::default()
            },
        );
        assert_eq!(
            wired.state.runtime.get("r1").state,
            vigilrec_contract::RoomPhase::Recording
        );
    }

    #[test]
    fn path_guard_covers_three_roots() {
        let (dir, cfg) = temp_cfg();
        let wired = build_temp(&dir, cfg).unwrap();
        assert!(wired.state.fs.contains(wired.layout.staging()));
        assert!(wired.state.fs.contains(wired.layout.archive()));
        assert!(wired.state.fs.contains(wired.layout.data_dir()));
    }

    /// 手改 `config.yml` 必须能生效（L0-7）。
    ///
    /// 走的是真链路：改文件 → 等 watcher 的 250ms 去抖窗口 → 快照更新。
    /// 不用「直接调 `reload_from_disk`」代替，因为要验证的正是「watcher 真的
    /// 挂上去了」——只测回调函数的话，`Wired.watcher` 是 `None` 也照样过。
    #[test]
    fn watcher_picks_up_manual_config_edit() {
        let (dir, mut cfg) = temp_cfg();
        cfg.recorder.interval = 20;
        let path = dir.path().join("config.yml");
        let wired = build_temp(&dir, cfg).unwrap();
        assert!(wired.watcher.is_some(), "监听器必须挂在 Wired 上并保活");

        // 手改：只动一个字段，其余保持原样。
        let mut on_disk = (*wired.store.load_full()).clone();
        on_disk.recorder.interval = 45;
        vigilrec_config::save(&on_disk, &path).unwrap();

        // 去抖窗口 250ms + 一次文件系统事件派发；给到 3s 足够宽松。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if wired.store.load_full().recorder.interval == 45 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!(
            "手改配置文件后 3s 内未生效，当前 interval = {}",
            wired.store.load_full().recorder.interval
        );
    }

    /// 手改写坏时保留旧配置，服务继续可用。
    ///
    /// 这条比「能生效」更重要：`config.yml` 是唯一配置来源，一次缩进写错就让
    /// 进程带着半份配置跑（或直接崩）是不可接受的。
    #[test]
    fn watcher_keeps_old_config_on_broken_edit() {
        let (dir, mut cfg) = temp_cfg();
        cfg.recorder.interval = 20;
        let path = dir.path().join("config.yml");
        let wired = build_temp(&dir, cfg).unwrap();

        std::fs::write(&path, "rpc:\n  bind: [oops\n").unwrap();
        // 等两倍去抖窗口：让事件走完，确认它确实没有把快照改坏。
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert_eq!(
            wired.store.load_full().recorder.interval,
            20,
            "坏 YAML 不该影响运行中的配置"
        );
        assert_eq!(wired.state.config.version(), 0, "失败不取号");
    }

    /// 启动收尾必须跳过正在录制的房间，否则会截断它的 staging 文件。
    #[test]
    fn startup_finalize_skips_running_rooms() {
        let (dir, cfg) = temp_cfg();
        let wired = build_temp(&dir, cfg).unwrap();
        let a = wired
            .repo
            .open_session(
                "room-a",
                "x",
                "host-a",
                None,
                "hls",
                "/tmp/a.mp4",
                "/tmp/a.idx",
                1_000,
                0,
                None,
                None,
            )
            .unwrap();
        let b = wired
            .repo
            .open_session(
                "room-b",
                "x",
                "host-b",
                None,
                "hls",
                "/tmp/b.mp4",
                "/tmp/b.idx",
                2_000,
                0,
                None,
                None,
            )
            .unwrap();
        wired.engine.mark_running_for_test("room-a");

        let pending = wired
            .engine
            .filter_running_sessions(wired.repo.sessions_needing_finalize().unwrap());
        assert_eq!(pending.len(), 1, "正在录的房间不该进入收尾列表");
        assert_eq!(pending[0].id, b.id);
        assert_ne!(pending[0].id, a.id);
    }

    /// 写一个能通过 ffprobe 的极小 mp4（0.5s）。
    ///
    /// 时长必须 ≥ `MIN_PLAYABLE_SECS`（0.3s）：合并层把更短的残片判成空片
    /// （断流瞬间的容器头），夹具要模拟「真实可归档的短片」。
    fn write_tiny_mp4(dest: &std::path::Path) {
        let out = dest.with_extension("made.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=16x16:r=25:d=0.5",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                "0.5",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                out.to_string_lossy().as_ref(),
            ])
            .status()
            .expect("需要 ffmpeg 生成测试用 mp4");
        assert!(st.success(), "ffmpeg 生成测试 mp4 失败");
        std::fs::rename(&out, dest).unwrap();
    }

    /// 遗留会话走完 resume_from + 归档后，状态终结且产物入库。
    #[tokio::test]
    async fn startup_finalize_archives_interrupted_session() {
        let (dir, mut cfg) = temp_cfg();
        cfg.recorder.min_file_size_mb = 0;
        cfg.recorder.min_valid_duration = 0.0;
        let wired = build_temp(&dir, cfg).unwrap();

        let media = dir.path().join("staging").join("legacy.mp4");
        let index = media.with_extension("idx");
        std::fs::create_dir_all(media.parent().unwrap()).unwrap();
        // 真实容器：可播判定在归档之前，纯占位字节会走「不可播放 → 保留
        // staging 等人工处理」，那才是正确行为（不能让认不出的文件冒充成品）。
        write_tiny_mp4(&media);
        std::fs::write(&index, "").unwrap();
        let sess = wired
            .repo
            .open_session(
                "room-legacy",
                "x",
                "host-legacy",
                None,
                "hls",
                &media.display().to_string(),
                &index.display().to_string(),
                1_000,
                0,
                None,
                None,
            )
            .unwrap();

        let done = wired
            .engine
            .finalize_startup_sessions(vec![sess.clone()])
            .await;
        assert_eq!(done, vec![sess.id]);
        let after = wired.repo.get_session(sess.id).unwrap().unwrap();
        assert_eq!(after.status, vigilrec_state::SessionStatus::Completed);
        assert!(after.artifact_id.is_some(), "归档后必须回填 artifact_id");
        assert!(!media.exists(), "staging 媒体应已移入归档");
    }
}
