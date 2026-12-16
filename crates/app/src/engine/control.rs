use super::helpers::*;
use super::*;

#[async_trait]
impl RoomControl for Engine {
    /// 添加房间时的一次性预校验：只有 Stripchat 能「一次请求换回内部 ID」。
    ///
    /// 成功就把 ID 交给接入层写进运行态/`rooms` 表，之后探测直接走 v2 按 ID
    /// 查询（改名也能跟随）；上游抖动/限流一律放行，不把用户挡在门外。
    async fn precheck_room(
        &self,
        platform: &str,
        url: &str,
    ) -> Result<vigilrec_httpd::app::RoomPrecheck, ApiError> {
        use vigilrec_httpd::app::RoomPrecheck;
        let ctx = self.platform_ctx(platform)?;
        match vigilrec_sources::platform_ops::precheck_room(&ctx, platform, url).await {
            Ok(vigilrec_sources::platform_ops::PrecheckOutcome::Skipped) => {
                Ok(RoomPrecheck::Skipped)
            }
            Ok(vigilrec_sources::platform_ops::PrecheckOutcome::Confirmed(id)) => {
                Ok(RoomPrecheck::Confirmed(id))
            }
            Ok(vigilrec_sources::platform_ops::PrecheckOutcome::Missing) => {
                Ok(RoomPrecheck::Missing)
            }
            Err(e) => {
                tracing::warn!(platform, url, error = %e, "平台预校验失败，放行添加");
                Ok(RoomPrecheck::Skipped)
            }
        }
    }

    async fn start(&self, room_id: &str) -> Result<(), ApiError> {
        // `start_room` 需要 `Arc<Self>`（后台任务要持有引擎），而 trait 只给 `&self`。
        // 用 `Arc::increment_strong_count` 这类手法拿 Arc 是不安全的（`forbid(unsafe_code)`），
        // 所以引擎在装配时就把自己登记进一个弱引用槽，这里取出升级。
        let arc = self
            .arc()
            .ok_or_else(|| ApiError::unavailable("录制引擎"))?;
        arc.start_room(room_id, true).await
    }

    async fn arm(&self, room_id: &str) -> Result<(), ApiError> {
        // 只武装、不探测：离线房间也要能「开监控，等开播」。
        self.set_armed(room_id, true);
        Ok(())
    }

    async fn stop(&self, room_id: &str) -> Result<(), ApiError> {
        // 停止录制 = 解除武装，但保持 enabled（继续探测在线状态，不退出监控）。
        // 与参考实现一致：即便此刻没在录，stop 也返回成功并解除武装。
        self.set_armed(room_id, false);
        // **不摘句柄**：只发取消信号，等任务自己收尾（flush/合并/归档）后按 token
        // 摘除。若这里立即 remove，task 收尾期间再 start 会插入新任务，旧任务结束
        // 时把新句柄删掉，造成「停不掉 + 双录」。
        let cancelled = match self.rooms.jobs.lock().get(room_id) {
            Some(h) if !h.cancel.is_cancelled() => {
                h.cancel.cancel();
                true
            }
            _ => false,
        };
        if cancelled {
            self.push_event(
                EventLevel::Info,
                NotifyCategory::Recording,
                "room.stopping",
                room_id,
            );
        }
        Ok(())
    }

    fn is_running(&self, room_id: &str) -> bool {
        Engine::is_running(self, room_id)
    }

    async fn probe(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room(room_id).await
    }

    async fn probe_lite(&self, room_id: &str) -> Result<ProbeResult, ApiError> {
        self.probe_room_lite(room_id).await
    }

    async fn test_platform(&self, platform: &str, url: &str) -> Result<ProbeResult, ApiError> {
        self.test_platform_url(platform, url).await
    }

    async fn agora_sign_test(
        &self,
        channel: &str,
        uid: &str,
    ) -> Result<AgoraSignTestResult, ApiError> {
        // 显式频道不走 adapter_ctx，先同步一次 Kiwi 网关参数。
        vigilrec_sources::kiwi::sync_from_config(&self.store.load_full());
        // 空频道 = 用半糖在线列表第一个房间的真实频道。走完整适配器链路
        // （列表 → 详情 → real_room_id → kiwi 签发），比固定假频道更能验证实现。
        if channel.trim().is_empty() {
            return self.agora_sign_test_first_room().await;
        }
        // 与半糖录制同一条签发链：多彩游客身份 + relogin + 统一缓存（2026-12-15 统一）。
        let ch = channel.to_string();
        let sign_uid = uid.trim().to_string();
        // kiwi 签名是同步阻塞的网络往返（8003 UDP + 9648 KCP），必须丢到阻塞池，
        // 否则会卡住整个 tokio worker，把面板与录制一起拖死。
        let started = vigilrec_config::clock::mono();
        let cred = tokio::task::spawn_blocking(move || {
            vigilrec_sources::adapters::duocai_agora::sign_duocai_agora(&ch, &sign_uid)
        })
        .await
        .map_err(|e| ApiError::unavailable(format!("签名任务失败：{e}")))?
        .map_err(|e| ApiError::bad_request("agora.sign_failed", format!("半糖签名失败：{e}")))?;
        Ok(AgoraSignTestResult {
            channel: cred.channel,
            uid: cred.uid,
            app_id: cred.app_id,
            token_prefix: cred.token.chars().take(8).collect(),
            token_len: cred.token.len(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    fn mouflon_keys(&self) -> Result<Vec<vigilrec_media::MouflonEntry>, ApiError> {
        Ok(self.mouflon.read().entries())
    }

    fn mouflon_insert(
        &self,
        pkey: &str,
        pdkey: Option<&str>,
        keystream: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut keys = self.mouflon.write();
        // `pdkey` 与 `keystream` 都写（而不是只写 keystream）：keystream 优先级
        // 更高，但 pdkey 是它的来源——只留 keystream 的话，下次平台换回
        // `sha256(pdkey)` 加密方式就再也解不开了。
        if let Some(pd) = pdkey {
            keys.insert_pdkey(pkey, pd);
        }
        if let Some(hex) = keystream {
            keys.insert_keystream_hex(pkey, hex)
                .map_err(|e| ApiError::bad_request("mouflon.bad_keystream", e))?;
        }
        Ok(())
    }

    fn mouflon_remove(&self, pkey: &str) -> Result<bool, ApiError> {
        Ok(self.mouflon.write().remove(pkey))
    }

    async fn mouflon_sync(&self) -> Result<usize, ApiError> {
        self.sync_mouflon_keys()
            .await
            .map_err(|e| ApiError::bad_request("mouflon.sync_failed", e))
    }
}

impl Engine {
    /// 半糖签名自检（真实房间版）：取在线列表第一个房间，解析真实频道后签发。
    ///
    /// 直接复用适配器 `probe` + `resolve`，不在这里重写「详情 → real_room_id」
    /// 与凭据优先级——否则自检通过而正式录制走另一条路径，等于没测。
    async fn agora_sign_test_first_room(&self) -> Result<AgoraSignTestResult, ApiError> {
        let (platform, sub) = vigilrec_sources::capability::agora_sign_test_source();
        let cfg = self.store.load_full();
        let ctx = self.platform_ctx(platform)?;
        let mut selectors = BTreeMap::new();
        selectors.insert("sub".to_string(), sub.to_string());
        let page = vigilrec_sources::platform_ops::candidates(
            &ctx,
            platform,
            &vigilrec_sources::add_model::CandidateQuery {
                selectors,
                q: String::new(),
                limit: 500,
                offset: 0,
            },
        )
        .await
        .map_err(|e| ApiError::unavailable(format!("拉取半糖在线列表失败：{e}")))?;
        let room = page
            .items
            .iter()
            .find(|r| r.online)
            .or_else(|| page.items.first())
            .ok_or_else(|| ApiError::bad_request("platform.no_rooms", "半糖在线列表为空"))?;
        let url = format!("{platform}://{sub}/{}", room.key);
        let adapter = self.adapters.for_platform(platform).ok_or_else(|| {
            ApiError::bad_request(
                "unknown_platform",
                format!(
                    "未知平台：{platform}（可用：{}）",
                    self.adapters.names().join("/")
                ),
            )
        })?;
        let room_cfg = vigilrec_config::RoomConfig {
            platform: platform.to_string(),
            url,
            name: room.name.clone(),
            enabled: Some(true),
            important: false,
            profile: None,
        };
        let client = self.client_for(&room_cfg, &cfg);
        let profile = self.profile_for(&room_cfg, &cfg);
        let actx = self.adapter_ctx(&cfg, &room_cfg, &profile, client);
        let roomref = RoomRef {
            platform: &room_cfg.platform,
            url: &room_cfg.url,
            name: &room_cfg.name,
        };
        let started = vigilrec_config::clock::mono();
        let probe = adapter
            .probe(&actx, &roomref)
            .await
            .map_err(|e| ApiError::bad_request("probe_failed", format!("探测失败：{e}")))?;
        if !probe.live() {
            return Err(ApiError::bad_request(
                "agora.room_offline",
                format!("示例房间 {} 未开播", room.key),
            ));
        }
        let plan = adapter.resolve(&actx, &probe).await.map_err(|e| {
            ApiError::bad_request("agora.sign_failed", format!("半糖签名失败：{e}"))
        })?;
        let StreamPlan::WebRtc(w) = plan else {
            return Err(ApiError::bad_request(
                "agora.not_webrtc",
                "示例房间返回的不是 WebRTC 流",
            ));
        };
        Ok(AgoraSignTestResult {
            channel: w.channel,
            uid: w.uid.to_string(),
            app_id: w.app_id,
            token_prefix: w.token.chars().take(8).collect(),
            token_len: w.token.len(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[async_trait]
impl PostControl for Engine {
    async fn run_artifact(&self, artifact_id: &str) -> Result<(), ApiError> {
        let artifact = self
            .repo
            .get_artifact(artifact_id)
            .map_err(|e| ApiError::internal(format!("读产物失败：{e}")))?
            .ok_or_else(|| ApiError::not_found(format!("产物不存在：{artifact_id}")))?;
        let cfg = self.store.load_full();
        let room = cfg
            .rooms
            .iter()
            .find(|r| room_id_for(&r.url) == artifact.room_id)
            .cloned()
            .unwrap_or_else(|| vigilrec_config::RoomConfig {
                platform: "generic".to_string(),
                url: String::new(),
                name: artifact.room_id.clone(),
                enabled: Some(true),
                important: false,
                profile: None,
            });
        let ready = artifact_ready_from_record(&artifact, &room.name);
        // `run_post` 要 `&self`，而 spawn 要求 `'static`：先把自己升级成
        // `Arc` 再搬进任务。拿不到（引擎已析构）就当调用失败。
        let engine = self
            .arc()
            .ok_or_else(|| ApiError::unavailable("后处理服务"))?;
        vigilrec_task::TaskSet::process_global().spawn("post-run", async move {
            let _ = engine.run_post(&ready, true).await;
        });
        Ok(())
    }

    /// P-7：HTTP DELETE 经此接缝进入 PostService → PostQueue 四权守卫。
    /// `delete_recording` 内含 cancel + 轮询等待，是阻塞操作，放到 blocking 线程。
    async fn delete_artifact(&self, path: &Path) -> Result<(), ApiError> {
        let post = self.post.clone();
        let target = path.to_path_buf();
        let _outcome = tokio::task::spawn_blocking(move || post.delete_recording(&target))
            .await
            .map_err(|e| ApiError::internal(format!("删除任务执行失败：{e}")))?
            .map_err(|e| {
                let msg = e.to_string();
                match e {
                    vigilrec_post::DeleteError::FileLocked => {
                        ApiError::conflict("artifact.recording", msg)
                    }
                    vigilrec_post::DeleteError::Busy(_) => ApiError::conflict("artifact.busy", msg),
                    vigilrec_post::DeleteError::Io { .. } => ApiError::internal(msg),
                }
            })?;
        // Deleted / AlreadyDeleted 都算成功，handler 随后删 repo 记录。
        Ok(())
    }
}

/// 启动收尾用的空清单源：收尾路径只构造 runner 恢复断点，不跑 `run()`。
pub(super) struct FinalizeSource;

#[async_trait]
impl vigilrec_capture::PlaylistSource for FinalizeSource {
    async fn fetch(
        &self,
    ) -> Result<vigilrec_capture::FetchedPlaylist, vigilrec_media::IngestError> {
        Err(vigilrec_media::IngestError::Ended)
    }
}

/// 启动收尾用的空分片器：与 `FinalizeSource` 配套，`fetch` 永不调用。
pub(super) struct FinalizeFetcher;

#[async_trait]
impl vigilrec_capture::SegmentFetcher for FinalizeFetcher {
    async fn fetch(
        &self,
        _job: &vigilrec_capture::DownloadJob,
        _limiter: &vigilrec_capture::DownloadRateLimiter,
        _cancel: &vigilrec_capture::CancelFlag,
    ) -> vigilrec_capture::SegmentOutcome {
        vigilrec_capture::SegmentOutcome::Cancelled
    }
}
