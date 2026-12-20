use super::helpers::*;
use super::*;

/// 离线探测文本是否可回填：排除空串、频道号（等于房间 ID / URL 尾段）与平台离线占位文案。
///
/// 离线态多数平台只回频道 ID 或「主播当前离线。」占位，但抖音等平台离线仍给真实
/// 昵称/标题；仅在运行态为空时用它们回填，已有值绝不被离线结果覆盖。
fn offline_text_usable(text: &str, room_url: &str, room_id: &str) -> bool {
    let s = text.trim();
    if s.is_empty() || s == room_id || s.contains("当前离线") {
        return false;
    }
    let tail = room_url
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', '?'])
        .next()
        .unwrap_or("");
    s != tail
}

/// 由探测结果派生 `online_kind` 字符串；门票房命中 POINT 位时细分出 `point`（积分），
/// 否则用 `LiveStatus::online_kind()` 的默认值（`ticket`/`lobby`/…）。
fn online_kind_with_point(probe: &vigilrec_sources::Probe) -> String {
    match probe.resolved().online_kind() {
        Some(vigilrec_sources::OnlineKind::Ticket)
            if probe.flags.contains(vigilrec_sources::ProbeFlags::POINT) =>
        {
            "point".to_string()
        }
        Some(k) => k.as_str().to_string(),
        None => String::new(),
    }
}

impl Engine {
    /// 平台内部 ID 回填：适配器把 ID 放进 [`vigilrec_sources::Probe::source_id`]
    /// 时写进运行态，由 `RuntimeRegistry::remember` 落到 redb `rooms` 表。
    ///
    /// 有了它，下一轮探测就走「按 ID 查询」的主路径（stripchat `v2/broadcasts/{id}`），
    /// 主播改名后也不会因旧用户名 404 被误判「不存在」（docs/04 §4）。
    pub(crate) fn remember_source_id(&self, room_id: &str, probe: &vigilrec_sources::Probe) {
        let Some(id) = probe.source_id() else {
            return;
        };
        if self.runtime.get(room_id).source_model_id.as_deref() == Some(id) {
            return;
        }
        self.runtime
            .update(room_id, |v| v.source_model_id = Some(id.to_string()));
    }

    /// 房间引用（稳定 id 或配置里的房间名）→ 房间 ID（转推端点寻址用）。
    ///
    /// 优先按 id 精确匹配（Rex 插件用稳定 id 拼 `/stream/<id>`，避免同名房间
    /// 撞车），再按房间名兜底兼容旧客户端。
    pub(crate) fn room_id_by_name(&self, name: &str) -> Option<String> {
        let cfg = self.store.load_full();
        if let Some(r) = cfg.rooms.iter().find(|r| room_id_for(&r.url) == name) {
            return Some(room_id_for(&r.url));
        }
        cfg.rooms
            .iter()
            .find(|r| r.name == name)
            .map(|r| room_id_for(&r.url))
    }

    /// 录中周期刷新元数据（标题/主播/封面/在线）——只更新运行态，**不**中断录制
    /// （对齐参考 `manager.rs:699 actor.refresh_probe()`）。探测失败静默忽略。
    pub(crate) async fn refresh_room_meta(&self, room_id: &str) -> Result<(), (String, String)> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ("room_missing".to_string(), format!("房间不存在：{room_id}")))?;
        let adapter = self
            .adapters
            .for_platform(&room.platform)
            .ok_or_else(|| ("unknown_platform".to_string(), room.platform.clone()))?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| (source_error_code(&e), e.to_string()))?;
        self.remember_source_id(room_id, &probe);
        // 对齐参考 `actor.rs:650 refresh_probe`：录制中周期探测发现标题/主播变更时
        // 发 `title_changed` 事件（可观测性）。先取旧值再写，避免 update 闭包里再锁。
        let prev = self.runtime.get(room_id);
        // 平台没给标题（stripchat）时回落主播名，否则标题列会一直「检测中…」。
        let display_title = probe.display_title();
        let live = probe.live();
        let title_changed = live && !probe.title.is_empty() && probe.title != prev.room_name;
        let host_changed = live && !probe.streamer.is_empty() && probe.streamer != prev.host_name;
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            // 离线不动主播名/标题/封面：离线时平台多半只回频道 ID（SOOP 页面
            // `szBjNick` 回频道号、标题回「主播当前离线。」），覆盖会把记住的主播
            // 名顶成英文 ID。
            if live {
                // 探测未给出主播名时保留已记住的值，不用配置房间名/占位符覆盖。
                if !probe.streamer.is_empty() {
                    v.host_name = probe.streamer.clone();
                }
                if !display_title.is_empty() {
                    v.room_name = display_title;
                }
                if probe.cover.is_some() {
                    v.cover = probe.cover.clone();
                }
            }
        });
        if title_changed {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "title_changed",
                room_id,
            );
        }
        if host_changed {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "host_changed",
                room_id,
            );
        }
        Ok(())
    }

    /// 取房间当前的取流计划（探测 + 解析，不落库、不录制）。
    ///
    /// 与 `run_room` 的差别：不写运行态、不发事件、不检查并发上限。转推只是
    /// 「另一条读同一路流的消费者」，它不该在面板上把房间标成「录制中」。
    pub(crate) async fn plan_for(&self, room_id: &str) -> Result<StreamPlan, (String, String)> {
        let cfg = self.store.load_full();
        let room = self.room_cfg(&cfg, room_id).ok_or_else(|| {
            (
                "room_not_found".to_string(),
                format!("房间不存在：{room_id}"),
            )
        })?;
        self.plan_for_room(&cfg, &room).await
    }

    /// 未加入配置的全平台房间（Rex 浏览平台全量列表后直接转推）：
    /// 用临时 RoomConfig 走同一套探测+解析，不写配置/数据库。
    pub(crate) async fn relay_plan_for_ext(
        &self,
        platform: &str,
        url: &str,
    ) -> Result<StreamPlan, (String, String)> {
        let cfg = self.store.load_full();
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: url.to_string(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        self.plan_for_room(&cfg, &room).await
    }

    async fn plan_for_room(
        &self,
        cfg: &Arc<Config>,
        room: &vigilrec_config::RoomConfig,
    ) -> Result<StreamPlan, (String, String)> {
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            (
                "unknown_platform".to_string(),
                format!("未知平台：{}", room.platform),
            )
        })?;
        let client = self.client_for(room, cfg);
        let profile = self.profile_for(room, cfg);
        let ctx = self.adapter_ctx(cfg, room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| ("probe_failed".to_string(), format!("探测失败：{e}")))?;
        if !probe.live() {
            return Err((
                "room_offline".to_string(),
                format!("房间未在播（{}）", probe.status.as_str()),
            ));
        }
        adapter
            .resolve(&ctx, &probe)
            .await
            .map_err(|e| (source_error_code(&e), format!("解析失败：{e}")))
    }

    // ---------------------------------------------------------- 探测

    /// 单次探测：不落库、不录制，只回答「在播吗、标题是什么、走什么协议」。
    pub(crate) async fn probe_room(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_inner(room_id, true).await
    }

    /// 轻量探测：只回答「在播吗」，**不解析流协议**。
    ///
    /// 前端点「录制」前的预检只需要 `live`：真正开录时 `run_room` 自己会
    /// resolve。而 BIGO 的 resolve 要走 native pJoin/Hub，单次可达约 10 秒，
    /// 预检再跑一遍等于让用户在「检查中…」白等一轮。
    pub(crate) async fn probe_room_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_inner(room_id, false).await
    }

    async fn probe_room_inner(
        &self,
        room_id: &str,
        resolve: bool,
    ) -> Result<ProbeResult, ApiError> {
        let cfg = self.store.load_full();
        let room = self
            .room_cfg(&cfg, room_id)
            .ok_or_else(|| ApiError::not_found(format!("房间不存在：{room_id}")))?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：{}（可用：{}）",
                    room.platform,
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let started = vigilrec_config::clock::mono();
        // 单次探测最多等 6 秒：wreq 客户端级超时是 30 秒，叠加 3 次重试会让
        // 「检查中…」白等半分钟；这里整体截断，超时按不可达处理。
        let probe =
            match tokio::time::timeout(Duration::from_secs(6), adapter.probe(&ctx, &roomref)).await
            {
                Ok(Ok(probe)) => probe,
                Ok(Err(e)) => {
                    let msg = format!("探测失败：{e}");
                    // 必须落 last_error：否则前端 live_status 仍为 unknown 且无错误，
                    // 会一直停在「检测中…」。
                    self.set_error_quiet(room_id, "probe_failed", &msg);
                    return Err(ApiError::bad_request("probe_failed", msg));
                }
                Err(_) => {
                    let msg = "探测超时（6s）：平台接口不可达".to_string();
                    self.set_error_quiet(room_id, "probe_failed", &msg);
                    return Err(ApiError::bad_request("probe_failed", msg));
                }
            };
        self.metrics
            .record_probe(u64::try_from(started.elapsed().as_millis()).unwrap_or(0));
        self.set_live(
            room_id,
            probe.resolved(),
            probe.flags.contains(vigilrec_sources::ProbeFlags::POINT),
        );
        self.clear_error(room_id);
        self.remember_source_id(room_id, &probe);

        // 探测阶段就把「能解析出什么协议」答出来：用户点「探测」是想知道
        // 这个房间该走 HLS 还是 FLV，而不是只想知道在不在播。
        // lite 模式跳过这一步：resolve 可能很慢（BIGO native pJoin/Hub），
        // 而开录前预检只关心在不在播。
        let plan_tag = if resolve {
            match adapter.resolve(&ctx, &probe).await {
                Ok(plan) => Some(plan_tag(&plan)),
                Err(_) => None,
            }
        } else {
            None
        };
        let live = probe.live();
        let plat_room_type = probe.plat_room_type();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            // 离线只更新在线状态与协议标签，不碰主播名/标题/封面：离线态平台
            // 通常只回频道 ID 与「主播当前离线。」这类占位文案（SOOP 实测），
            // 写进去等于把记住的主播名清成英文 ID。
            if live {
                if !probe.streamer.is_empty() {
                    v.host_name = probe.streamer.clone();
                }
                // 平台无标题时回落主播名（见 Probe::display_title）。
                let name = probe.display_title();
                if !name.is_empty() {
                    v.room_name = name;
                }
                // 封面只在成功拿到非空 URL 时覆盖：平台偶尔一次返回空封面不该
                // 抹掉上一次的好图。进程重启后运行态为空，必须靠这里回填，否则
                // 离线房间会一直停在首字母占位（旧实现只在开录路径写 cover）。
                if let Some(c) = probe.cover.as_deref().filter(|s| !s.trim().is_empty()) {
                    v.cover = Some(c.to_string());
                }
            }
            // 平台侧房间类型（鲍鱼门票/计时/密码/等级）：None=平台不区分，
            // 保持原值不清空——与封面同款「空值不覆盖」语义。
            if let Some(t) = plat_room_type {
                v.room_type = t;
            }
            // lite 模式没有 resolve 结果：不能拿 None 覆盖上一次的有效协议标签。
            if resolve {
                v.stream_plan = plan_tag.clone();
            }
        });
        Ok(ProbeResult {
            live: probe.live(),
            live_status: probe.resolved().as_str().to_string(),
            online: probe.resolved().online_kind().is_some(),
            online_kind: online_kind_with_point(&probe),
            host_name: non_empty(&probe.streamer),
            room_name: non_empty(&probe.title),
            cover: probe.cover.filter(|s| !s.trim().is_empty()),
            stream_plan: plan_tag,
            stream_error: None,
        })
    }

    /// 用某平台的适配器试跑一条链接，不建房间、不落库、不改运行态。
    ///
    /// 与 [`Self::probe_room`] 的三处差别，都是为了「配置完当场验证」这个用途：
    /// - 房间是临时拼的（只取 platform/url），所以平台还没建任何房间也能测；
    /// - 不写 `RuntimeRegistry`：测一次不该在面板上留下「这个平台在播」的痕迹，
    ///   也不该触发 `set_live` 让编排器以为可以开录；
    /// - 不记 `record_probe` 指标：那是房间级探测量，混进平台自检会让
    ///   `ProbeBudget` 的统计失真。
    ///
    /// `resolve` 失败不回错误而是折进 `stream_error`：探测通了但取不到流
    /// （典型是 Cookie 过期导致 403）正是用户最需要看到的信息，直接报错会把
    /// 「在播但取不到流」和「链接都不通」混成同一个失败。
    /// 给「没有房间」的平台级调用（子平台列表、强制登录）组装适配器上下文。
    ///
    /// 与 `test_platform_url` 的差别只是没有房间 URL：鲍鱼的子平台列表与登录
    /// 都不针对某个房间，凭据从 `platforms_cfg.baoyu` 取，出口按平台级
    /// `use_proxy` 决定。用一个空 URL 的临时 `RoomConfig` 走同一套
    /// `client_for` / `profile_for`，是为了让「平台级调用」和「房间级调用」
    /// 拿到完全一致的出口与域策略——另写一套构造必然在两处漂移。
    pub(super) fn platform_ctx(&self, platform: &str) -> Result<AdapterCtx, ApiError> {
        let cfg = self.store.load_full();
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: String::new(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        Ok(self.adapter_ctx(&cfg, &room, &profile, client))
    }

    pub(crate) async fn test_platform_url(
        &self,
        platform: &str,
        url: &str,
    ) -> Result<ProbeResult, ApiError> {
        let cfg = self.store.load_full();
        let adapter = self.adapters.for_platform(platform).ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：{platform}（可用：{}）",
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let room = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url: url.to_string(),
            name: String::new(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let probe = adapter
            .probe(&ctx, &roomref)
            .await
            .map_err(|e| ApiError::bad_request("probe_failed", format!("探测失败：{e}")))?;
        let (plan_tag, stream_error) = match adapter.resolve(&ctx, &probe).await {
            Ok(plan) => (Some(plan_tag(&plan)), None),
            Err(e) => (None, Some(format!("{e}"))),
        };
        Ok(ProbeResult {
            live: probe.live(),
            live_status: probe.resolved().as_str().to_string(),
            online: probe.resolved().online_kind().is_some(),
            online_kind: online_kind_with_point(&probe),
            host_name: non_empty(&probe.streamer),
            room_name: non_empty(&probe.title),
            cover: probe.cover.filter(|s| !s.trim().is_empty()),
            stream_plan: plan_tag,
            stream_error,
        })
    }

    /// 编排层用的轻量探测：只问「在播吗」，不解析取流地址。
    /// 与 [`Self::probe_room`] 的差别是**不做 resolve**。resolve 要额外打一次上游
    /// （拿播放列表/播放地址），而 reconcile 每轮对每个房间只关心「要不要开录」；
    /// 真开录时 `run_room` 自己会 resolve。每轮多做一次 resolve 等于把探测请求量
    /// 翻倍，正是 `ProbeBudget` 要压下去的那部分。
    pub(crate) async fn probe_status(&self, room_id: &str) -> Result<LiveStatus, StreamEnd> {
        let cfg = self.store.load_full();
        let room = self.room_cfg(&cfg, room_id).ok_or_else(|| {
            StreamEnd::control(
                MediaEnd::Fatal,
                "room_missing",
                format!("房间不存在：{room_id}"),
            )
            .with_retryable(false)
            .with_metric_code("config_missing")
            .with_recovery(Recovery::PausePermanent)
        })?;
        let adapter = self.adapters.for_platform(&room.platform).ok_or_else(|| {
            StreamEnd::control(
                MediaEnd::Fatal,
                "unknown_platform",
                format!("未知平台：{}", room.platform),
            )
            .with_retryable(false)
            .with_metric_code("config_missing")
            .with_recovery(Recovery::PausePermanent)
        })?;
        let client = self.client_for(&room, &cfg);
        let profile = self.profile_for(&room, &cfg);
        let ctx = self.adapter_ctx(&cfg, &room, &profile, client);
        let roomref = RoomRef {
            platform: &room.platform,
            url: &room.url,
            name: &room.name,
        };
        let started = vigilrec_config::clock::mono();
        // 房间探测给 20s 硬预算：底层 GET 单请求 30s、最多重试 3 次，直接放任
        // 会占用探测许可 90s，拖死同平台其它房间的调度。20s 后取消并按传输
        // 错误退避重试（阶段总上限 30s）。
        let probe_result = match tokio::time::timeout(
            std::time::Duration::from_millis(PROBE_ROOM_TIMEOUT_MS),
            adapter.probe(&ctx, &roomref),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(SourceError::Network(vigilrec_net::NetError::Timeout(
                format!("房间探测超过 {PROBE_ROOM_TIMEOUT_MS}ms"),
            ))),
        };
        let probe = match probe_result {
            Ok(p) => {
                // 记录短缓存：调度器确认在播后通常几百毫秒内就会调 run_room 开录，
                // 复用这份结果可省掉同房间的一次重复探测请求。
                self.stash_probe(room_id, &p);
                p
            }
            // 区分「我们的网络坏了」与「这个房间/账号没了」：房间级接口传输失败
            // （超时/连接重置/EOF）时再打一次平台根域；根域能拿到任意 HTTP 响应
            // 就说明网络是通的，失败只可能是该房间不存在（删号后旧接口被
            // CloudFront 直接断连是常见形态）。此时撤掉本次代理降级事件，
            // 不把「房间没了」报成「网络不好」。
            // 传输失败（超时/重置/EOF）**不等于**账号不存在：代理抖动、平台风控
            // 挑战（403 挑战页）都只表现为「这一次请求没成」。`NotFound` 只由
            // 适配器在拿到明确证据（HTTP 404/410 或错误体）时给出。
            Err(e) => return Err(source_error_end(&e, format!("探测失败：{e}"))),
        };
        self.metrics
            .record_probe(u64::try_from(started.elapsed().as_millis()).unwrap_or(0));
        // 媒体层刚确认「频道里没人推流」，而平台列表往往滞后几分钟仍报在线。
        // 覆盖窗口内以媒体事实为准显示离线，避免面板「在线却录不到」来回跳。
        let status = if probe.live() && self.rooms.no_publisher_active(room_id) {
            LiveStatus::Offline
        } else {
            probe.resolved()
        };
        self.set_live(
            room_id,
            status,
            probe.flags.contains(vigilrec_sources::ProbeFlags::POINT),
        );
        // 探测成功说明上一轮的错误快照已经过期；不清掉会让「需登录/检测失败」
        // 一直挂在房间上，即使主播已经恢复。
        self.clear_error(room_id);
        self.remember_source_id(room_id, &probe);
        let live = probe.live();
        let plat_room_type = probe.plat_room_type();
        self.runtime.update(room_id, |v: &mut RoomRuntimeView| {
            // 离线只更新封面：离线态平台通常只回频道 ID（SOOP 页面 `szBjNick`
            // 回频道号、标题回「主播当前离线。」），写进去会把记住的主播名和
            // 标题顶成英文 ID / 占位文案。
            if live {
                if !probe.streamer.is_empty() {
                    v.host_name = probe.streamer.clone();
                }
                // 平台无标题时回落主播名（见 Probe::display_title）。
                let name = probe.display_title();
                if !name.is_empty() {
                    v.room_name = name;
                }
            } else {
                // 离线时只补空值：抖音等离线仍给真实主播名/标题，重启后首探就能
                // 显示名字，不至于列表首行退化成房间 ID 短哈希。
                if v.host_name.trim().is_empty()
                    && offline_text_usable(&probe.streamer, &room.url, room_id)
                {
                    v.host_name = probe.streamer.trim().to_string();
                }
                if v.room_name.trim().is_empty()
                    && offline_text_usable(&probe.title, &room.url, room_id)
                {
                    v.room_name = probe.title.trim().to_string();
                }
            }
            // 封面照旧只在拿到非空 URL 时覆盖：周期探测是重启后封面回填的
            // 唯一入口（离线房间也一样）。
            if let Some(c) = probe.cover.as_deref().filter(|s| !s.trim().is_empty()) {
                v.cover = Some(c.to_string());
            }
            // 同上：None（非鲍鱼平台）不清空已知的房间类型。
            if let Some(t) = plat_room_type {
                v.room_type = t;
            }
        });
        Ok(status)
    }
}

/// 房间探测阶段硬预算（毫秒）。
///
/// 必须明显小于 [`crate::orchestrator::PROBE_STAGE_TIMEOUT_MS`]（30s），给退避
/// 与同平台其它房间留出预算。
const PROBE_ROOM_TIMEOUT_MS: u64 = 20_000;
