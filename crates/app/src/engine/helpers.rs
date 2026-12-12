use super::*;

/// 在跑的房间任务。
///
/// 只留 `CancelFlag` 不留 `JoinHandle`：`JoinHandle` 丢掉就是 detach，
/// 而 detach 正是我们要的语义——`stop` 返回后任务可能还在 flush 最后几片，
/// 这时候 `await` 它会卡住 HTTP 请求，`abort` 它会丢数据。
pub(super) struct JobHandle {
    pub(super) cancel: CancelFlag,
    /// 所属平台（录制公平配额按平台统计）。
    pub(super) platform: String,
    /// 单调任务号：任务收尾时只有 token 匹配才摘句柄。
    ///
    /// 防止「旧任务收尾时把新任务的句柄删掉」：stop 后立刻重开时，旧任务仍在
    /// finalize，若按 room_id 无条件 remove，会把新任务的句柄一起删掉，导致
    /// `is_running` 变假、调度再开一场（双录），且此后 stop 找不到句柄取消不了。
    pub(super) token: u64,
}

/// 一次待执行的滚动合并上下文；同一房间只保留**最新一份**。
pub(super) struct MergeJob {
    pub(super) cfg: Arc<Config>,
    pub(super) room: vigilrec_config::RoomConfig,
    pub(super) host: String,
    pub(super) layout: Layout,
    pub(super) part0_media: PathBuf,
}

/// 每房间合并执行器状态：同一时刻最多一个 worker，part 封口只更新 pending。
#[derive(Default)]
pub(super) struct MergeWorkerState {
    pub(super) running: bool,
    pub(super) pending: Option<MergeJob>,
}

/// 平台配额判定：返回 `(是否允许, 该平台份额)`。
///
/// 份额由 [`crate::engine::platform_quota`] 按**各平台启用房间数**算好传入，
/// 不再在这里按活跃平台均分。这样「A 1 个房间、B 19 个房间」时 B 能真正用满
/// 19 路，而不会被均分成 10 路、白空 9 个槽位。
pub(super) fn quota_allows(
    max: usize,
    share: usize,
    per: &BTreeMap<&str, usize>,
    platform: &str,
) -> (bool, usize) {
    let mine = per.get(platform).copied().unwrap_or(0);
    let total: usize = per.values().sum();
    (mine < share && total < max, share)
}

/// 磁盘水位看门狗：drop 时 abort，避免 run 结束后残留轮询任务。
pub(super) struct DiskWatchdog(pub(super) tokio::task::JoinHandle<()>);

impl Drop for DiskWatchdog {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 直链分块默认并发（对齐参考实现的保守起点，按积压再扩）。
pub(super) const DEFAULT_DIRECT_CONCURRENCY: usize = 4;

/// 只有「服务器不支持 Range」这一类错误可回退单连接；其它错误（凭据失效、
/// 资源变更、拼接失败）退回单连接只会再失败一次并掩盖根因。
pub(super) fn should_fall_back_to_single_connection(err: &str) -> bool {
    err.contains("不支持分块") || err.contains("忽略了 Range")
}

/// 按配置构造分片下载器：把 `record.segment_timeout_sec` 落到分片下载超时，
/// 防止单分片卡死拖住整轮 HLS/DASH 拉取。其余参数（重试/退避/验收策略）用默认，
/// 只覆盖分片超时——保持其它行为不变。
pub(super) fn segment_downloader_for(
    cfg: &Config,
    _room: &vigilrec_config::RoomConfig,
) -> SegmentDownloader {
    let seg = cfg.record.segment_timeout_sec.max(1) as u64;
    let timeouts =
        DownloadTimeouts::new(DEFAULT_METADATA_TIMEOUT_SECS, seg, DEFAULT_MP4_TIMEOUT_SECS);
    // 残体阈值对齐参考实现：<=1000 字节的正文不可能是有效分片（占位/残页），
    // 归一化为失败走统一重试；init 段走独立通道（`fetch_init`），不受此限制。
    let policy = vigilrec_media::SegmentPolicy {
        min_bytes: vigilrec_capture::TINY_SEGMENT_BYTES + 1,
        ..Default::default()
    };
    SegmentDownloader::new()
        .with_timeouts(timeouts)
        .with_policy(policy)
        .with_candidates(std::sync::Arc::new(
            vigilrec_sources::cdn::cdn_candidates_for,
        ))
}

/// Agora 音频模式：读 `agora.audio_mode`，**默认 `Copy`（零转码红线）**。
///
/// 单独抽成函数是为了让「生产路径真的按 config 选值」可离线单测——
/// 构造完整 `Engine` 要连仓库、事件总线和一堆 `Arc`，而这里只关心配置解析。
pub(super) fn agora_audio_mode(cfg: &Config) -> vigilrec_agora::AudioMode {
    vigilrec_agora::AudioMode::parse(&cfg.agora.audio_mode)
}

/// 落盘大小：文件取 len，目录递归求和（WebRTC 产物是目录下的多个文件）。
pub(super) fn media_bytes(p: &Path) -> u64 {
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| media_bytes(&e.path()))
                    .sum()
            })
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// 从台账记录重建 [`ArtifactReady`]（启动补做 / 人工重跑用）。
pub(super) fn artifact_ready_from_record(
    rec: &vigilrec_state::ArtifactRecord,
    host: &str,
) -> ArtifactReady {
    let started_at = rec
        .created_at
        .saturating_sub(i64::try_from(rec.duration_ms).unwrap_or(0));
    ArtifactReady {
        artifact_id: rec.id.clone(),
        room_id: rec.room_id.clone(),
        path: PathBuf::from(&rec.path),
        container: rec.container.clone(),
        duration_sec: rec.duration_ms as f64 / 1000.0,
        bytes: rec.size_bytes,
        started_at,
        ended_at: rec.created_at,
        parts: Vec::new(),
        meta: std::collections::BTreeMap::from([("host".to_string(), host.to_string())]),
    }
}

/// 从事件派生台账记录：字段只在一处映射，避免「事件口径」与「库口径」漂移。
pub(super) fn artifact_record_from_ready(
    ready: &ArtifactReady,
    session_id: u64,
    source_sessions: Vec<u64>,
    suspect: bool,
) -> vigilrec_state::ArtifactRecord {
    vigilrec_state::ArtifactRecord {
        id: ready.artifact_id.clone(),
        session_id,
        room_id: ready.room_id.clone(),
        path: ready.path.to_string_lossy().to_string(),
        size_bytes: ready.bytes,
        duration_ms: (ready.duration_sec.max(0.0) * 1000.0) as u64,
        container: ready.container.clone(),
        verified: true,
        suspect,
        created_at: ready.ended_at,
        post_tasks: Vec::new(),
        source_sessions,
    }
}

/// 会话记录 → 事件里的分片引用。
pub(super) fn session_part_ref(rec: &vigilrec_state::models::SessionRecord) -> PartRef {
    PartRef {
        run_id: rec.run_id,
        part_no: rec.part_no,
        media_path: PathBuf::from(&rec.media_path),
        index_path: PathBuf::from(&rec.index_path),
        started_ms: rec.started_at,
        container: rec.protocol.clone(),
    }
}

/// 录制进度采样任务：每秒把写盘账本写进运行态。
///
/// 与参考实现 `recorder {bytes, segments, gaps, duration}` 同口径。写线程是唯一
/// 知道「已写多少字节/多少片」的地方，但 `SessionWriter` 已被 `SessionRunner`
/// 独占，所以这里用 `Arc<ProgressCounters>` 句柄做旁路快照；FLV/直链这类没有
/// 分片账本的路径传 `None`，退化成「文件大小 + 墙上时钟」。
/// 进度采样要看的「当前媒体」。
///
/// - `Fixed`：一个固定文件/目录（HLS 当前 part、FLV 入口、Direct 文件）。
/// - `Current`：随分片轮转更新的当前片路径。用于 WebRTC 这类没有写线程账本、
///   且封口片会被合并转移走的会话——只量当前片，避免把已转移的片重复计入。
pub(super) enum ProgressMedia {
    Fixed(PathBuf),
    Current(Arc<std::sync::Mutex<PathBuf>>),
}

/// 一次录制会话的标识信息（收尾/后处理要用，单独打包免得参数表越拉越长）。
pub(super) struct SessionRef<'a> {
    pub(super) cfg: &'a Arc<Config>,
    pub(super) room: &'a vigilrec_config::RoomConfig,
    pub(super) host: &'a str,
    pub(super) room_id: &'a str,
    pub(super) started_ms: i64,
    /// 录制计划声明的协议；归档前是否走零转码合并由它决定。
    pub(super) protocol: &'a str,
}

/// 归档成功后清源 + 收空目录（核对表 C-17 / §4.4）。
///
/// `keep_source=true` 时源文件必须原样保留：既不删媒体/索引，也不收目录。
/// 否则先 `remove_session` 删本会话媒体与残留 `.idx`（索引若已 rename 到归档侧
/// 则按 NotFound 容忍），再 `prune_empty_dirs` 自 `<platform>/<host>/<日期>` 向上
/// 收空目录，到 staging 根为止（不含根）。清理失败只告警——产物已落盘，残缺的
/// 清理不该让整次收尾回滚。
pub(super) fn cleanup_staging_after_archive(
    layout: &Layout,
    paths: &vigilrec_state::SessionPaths,
    keep_source: bool,
    run_media: &[PathBuf],
) {
    if keep_source {
        return;
    }
    // 覆盖所有 part：优先用本次 run 的台账路径（每个 part 的名字时间戳各不相同），
    // 台账缺失时才退回「同基名扫目录」的老口径。逐个删（`remove_session` 容忍缺失）。
    for media in run_media {
        let index = media.with_extension("idx");
        if let Err(e) = remove_session(media, &index) {
            tracing::warn!(
                error = %e,
                media = %media.display(),
                "归档后清源失败（产物已落盘，仅残留 staging 源文件）"
            );
        }
    }
    // part0 自身的索引（`paths.index`）若未被上面覆盖（stem 一致时已删），再补删一次。
    let _ = remove_session(&paths.media, &paths.index);
    match prune_empty_dirs(&paths.dir, layout.staging_root_of(&paths.dir)) {
        Ok(removed) if removed > 0 => {
            tracing::debug!(removed, "已收掉 staging 空目录");
        }
        Err(e) => {
            tracing::warn!(error = %e, "收 staging 空目录失败（产物已落盘）");
        }
        Ok(_) => {}
    }
}

/// 收尾是否走「按组合同归档」。
///
/// 所有录制流程统一走这条路径：HLS/DASH 顺序追加、FLV/RTMP 轮转、Agora 收尾
/// 分段，产物都是「同 run 的多个 part」。单片时合并器会直接搬运/换封装，
/// 多片时按组产出成品。协议名参数仅为兼容调用点保留，落盘层不做协议分支。
pub(super) fn finalize_merge_enabled(_protocol: &str) -> bool {
    true
}

/// 收集本次 run 落在 staging 的全部 part 媒体文件（按 part 号升序）。
///
/// 开启合并时 part0 本身即 `<stem_base>-P01`，关闭合并且未切分时是无后缀单片；
/// 这里从 `part0_media` 反推目录、stem 基名与扩展名，扫描同目录的 `-P<nn>` 兄弟文件，
/// 一并按 part 号升序拼成合并输入（时间轴连续，可直接 `-c copy` 直拼，见 §18-3）。
///
/// 只认 part0 存在时才有意义——part0 不存在时直接返回空，交给上层按「无产物」处理。
pub(super) fn collect_run_parts(part0_media: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if !part0_media.is_file() {
        return out;
    }
    let dir = match part0_media.parent() {
        Some(d) => d.to_path_buf(),
        None => return vec![part0_media.to_path_buf()],
    };
    let ext = part0_media
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4")
        .to_string();
    // part0 若是切分后改名的 `-P01`，先剥掉 `-P<nn>` 后缀拿到真正的 stem 基名；
    // 未切分时 part0 无后缀，基名就是文件主名本身。
    let raw_base = match part0_media.file_stem().and_then(|s| s.to_str()) {
        Some(b) => b.to_string(),
        None => return vec![part0_media.to_path_buf()],
    };
    let base = strip_part_suffix(&raw_base).to_string();
    out.push(part0_media.to_path_buf());
    // 扫描 `<base>-P<nn>.<ext>` 兄弟文件（含 part0 自身的 `-P01` 名，去重靠 set 见下）。
    let mut parts: Vec<(u32, std::path::PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some(ext.as_str()) {
                continue;
            }
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s,
                None => continue,
            };
            // 形如 `<base>-P<digits>`：前缀必须精确等于 base，避免误收同名房间的别的 part。
            let rest = match stem.strip_prefix(&base).and_then(|r| r.strip_prefix("-P")) {
                Some(r) => r,
                None => continue,
            };
            if let Ok(n) = rest.parse::<u32>() {
                parts.push((n, path));
            }
        }
    }
    parts.sort_by_key(|(n, _)| *n);
    // 去重：part0 若本身就是 `-P01`，它已出现在 scanned parts 里，不要重复 push。
    let mut seen = std::collections::HashSet::new();
    seen.insert(part0_media.to_path_buf());
    for (_, p) in parts {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

/// 剥掉文件名里**尾部**的 `-P<digits>` 分片后缀，返回真正的 stem 基名。
///
/// 用于 `collect_run_parts` 从改名后的 part0（`...-P01`）反推合并基名。
pub(super) fn strip_part_suffix(stem: &str) -> &str {
    vigilrec_state::layout::strip_part_suffix(stem)
}

/// 从 `<stem>-P<nn>.<ext>` 文件名解析**内部** part 号（0 起）。
///
/// 文件名里的显示号从 1 起（`-P01` 即 part0），台账缺失时按 `n - 1` 兜底。
pub(super) fn parse_part_no(media: &Path) -> Option<u32> {
    let stem = media.file_stem()?.to_str()?;
    let (_, suffix) = stem.rsplit_once("-P")?;
    suffix.parse::<u32>().ok().map(|n| n.saturating_sub(1))
}

/// 某平台某腿该用哪个出口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LegChoice {
    /// 没有域级覆盖 → 用全局单例腿。
    Global,
    /// 有域级覆盖 → 用这个 URL 现建客户端。
    Domain(String),
}

/// 决定某平台某腿走全局还是域级。
///
/// 判据是 `overrides_leg` 而不是「URL 是否等于全局」：把平台腿显式覆盖成与
/// 全局相同的 URL 时也该走域级客户端——那是「把这条腿钉在本域」的语义，
/// 将来全局腿热更新时它不该跟着变。
pub(super) fn choose_leg(
    profile: &ResolvedProfile,
    platform: &str,
    leg: vigilrec_config::ProfileLeg,
) -> LegChoice {
    if profile.overrides_leg(platform, leg) {
        LegChoice::Domain(profile.proxy_for(platform, leg))
    } else {
        LegChoice::Global
    }
}

/// 取流计划声明的出口腿（06§3 `plan.proxy`）。
///
/// `Direct` 返回 `None`（不是第四腿，而是「不走代理」）。
pub(super) fn plan_leg(plan: &StreamPlan) -> Option<vigilrec_config::ProfileLeg> {
    let leg = match plan {
        StreamPlan::Hls(p) => p.proxy,
        StreamPlan::Dash(p) => p.proxy,
        StreamPlan::Flv(p) => p.proxy,
        StreamPlan::Direct(p) => p.proxy,
        StreamPlan::WebRtc(p) => p.proxy,
        StreamPlan::Rtmp(p) => p.proxy,
        // 原生媒体 BIGO 同样按源 IP 限地域，实际走 api 腿代理（见 NativePlan.proxy）。
        StreamPlan::Native(p) => p.proxy,
    };
    profile_leg_of(leg)
}

/// `config::ProfileLeg` → `net::ProxyLeg`：C12 之后 `net::ProxyLeg` 就是
/// `config::ProfileLeg` 的 re-export，二者是同一类型，这里只保留显式转发。
pub(super) fn proxy_leg_of(leg: vigilrec_config::ProfileLeg) -> ProxyLeg {
    leg
}

/// `sources::ProxyLeg` → `config::ProfileLeg`。
///
/// 映射唯一入口在 `sources::ProxyLeg::profile_leg()`（C12）；`Direct` 不是
/// 第四腿而是「不走代理」，映射成 `None` 由调用方显式直连。
pub(super) fn profile_leg_of(
    leg: vigilrec_sources::ProxyLeg,
) -> Option<vigilrec_config::ProfileLeg> {
    leg.profile_leg()
}

/// 非空才返回 `Some`（运行态里空串会显示成一个空格）。
pub(super) fn non_empty(s: &str) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// `sources::VariantPolicy` → `media::VariantPolicy`。
///
/// 两个 crate 各有一份同名枚举（`media` 不认识 `sources`，反之亦然），
/// 这里做唯一一处转换。
pub(super) fn media_variant(
    p: vigilrec_sources::VariantPolicy,
) -> vigilrec_media::m3u8::VariantPolicy {
    match p {
        vigilrec_sources::VariantPolicy::HighestBitrate => {
            vigilrec_media::m3u8::VariantPolicy::HighestBitrate
        }
        vigilrec_sources::VariantPolicy::First => vigilrec_media::m3u8::VariantPolicy::First,
        vigilrec_sources::VariantPolicy::MaxHeight(h) => {
            vigilrec_media::m3u8::VariantPolicy::MaxHeight(h)
        }
    }
}

/// `StreamPlan` → 面板要展示的标签。
pub(super) fn plan_tag(plan: &StreamPlan) -> StreamPlanTag {
    match plan {
        StreamPlan::Hls(h) => StreamPlanTag {
            protocol: "hls".to_string(),
            format: "m3u8".to_string(),
            quality: match h.variant {
                vigilrec_sources::VariantPolicy::HighestBitrate => "最高码率".to_string(),
                vigilrec_sources::VariantPolicy::First => "首个变体".to_string(),
                vigilrec_sources::VariantPolicy::MaxHeight(h) => format!("≤{h}p"),
            },
        },
        StreamPlan::Dash(d) => StreamPlanTag {
            protocol: "dash".to_string(),
            format: "mpd".to_string(),
            quality: match d.variant {
                vigilrec_sources::VariantPolicy::HighestBitrate => "最高码率".to_string(),
                vigilrec_sources::VariantPolicy::First => "首个变体".to_string(),
                vigilrec_sources::VariantPolicy::MaxHeight(h) => format!("≤{h}p"),
            },
        },
        StreamPlan::Flv(_) => StreamPlanTag {
            protocol: "flv".to_string(),
            format: "flv".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Rtmp(_) => StreamPlanTag {
            protocol: "rtmp".to_string(),
            format: "ts".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Native(_) => StreamPlanTag {
            protocol: "native".to_string(),
            format: "ts".to_string(),
            quality: "原画".to_string(),
        },
        StreamPlan::Direct(d) => StreamPlanTag {
            protocol: "direct".to_string(),
            format: format!("{:?}", d.container).to_ascii_lowercase(),
            quality: "原画".to_string(),
        },
        StreamPlan::WebRtc(_) => StreamPlanTag {
            protocol: "webrtc".to_string(),
            format: "rtp".to_string(),
            quality: "原画".to_string(),
        },
    }
}

/// 直链响应状态码 → 明确错误（码 + 类别）。
///
/// 401/403 视为鉴权失效（→ orchestrator 暂停并提示换 Cookie）；
/// 404/410 视为资源不存在（→ `upstream`，瞬时）；
/// 其余 4xx 视为永久错误；
/// 5xx/429 等可重试状态返回 `None`，交给分块下载器自身的重试逻辑。
///
/// 结束类别在这里（产生点）直接给出，`engine/lifecycle::decide` 不再按码反查。
pub(super) fn classify_direct_status(status: u16) -> Option<StreamEnd> {
    match status {
        401 | 403 => Some(StreamEnd::new(
            MediaEnd::AuthExpired,
            ErrCode::AuthExpired.as_str(),
            format!("直链鉴权失败（HTTP {status}），可能 Cookie 失效"),
        )),
        404 | 410 => Some(StreamEnd::new(
            MediaEnd::Transient,
            "upstream",
            format!("直链资源不存在（HTTP {status}）"),
        )),
        429 => None, // 限流：交给下载器退避重试
        s if (400..500).contains(&s) => Some(StreamEnd::new(
            MediaEnd::Fatal,
            "download_failed",
            format!("直链请求被拒绝（HTTP {s}）"),
        )),
        _ => None,
    }
}

/// 错误码 → 架构层 + 稳定码 + 是否可重试。
///
/// 这是「失败归口」的唯一分类表：引擎边界把 `(code, message)` 折成
/// [`LayerError`] 时只查这一张表。未知码归 `Infra` 而不是 panic——线上
/// 最怕的是「分类失败把录制进程带走」。
pub(super) fn classify_layer(code: &str) -> (Layer, &'static str, bool) {
    match code {
        // L1 接入适配：探测、解析、平台私有密钥。
        "offline" => (Layer::L1Sources, "offline", false),
        "AUTH_EXPIRED" => (Layer::L1Sources, "AUTH_EXPIRED", false),
        "rate_limited" => (Layer::L1Sources, "rate_limited", true),
        "upstream" => (Layer::L1Sources, "upstream", true),
        "unsupported" => (Layer::L1Sources, "unsupported", false),
        "network" => (Layer::L1Sources, "network", true),
        "decrypt_failed" => (Layer::L1Sources, "decrypt_failed", false),
        "probe_failed" => (Layer::L1Sources, "probe_failed", true),
        // L5 控制面：配置/调度层面根本找不到对象。
        "room_missing" | "unknown_platform" => (Layer::L5Control, "config_missing", false),
        // L2 协议取流。
        "NET_TIMEOUT" => (Layer::L2Protocol, "NET_TIMEOUT", true),
        "NET_RATE_LIMIT" => (Layer::L2Protocol, "NET_RATE_LIMIT", true),
        "NET_FORBIDDEN" => (Layer::L2Protocol, "NET_FORBIDDEN", false),
        "SEG_INVALID" => (Layer::L2Protocol, "SEG_INVALID", true),
        "CDN_DOWN" => (Layer::L2Protocol, "CDN_DOWN", true),
        "stream_ended" => (Layer::L2Protocol, "stream_ended", false),
        // 平台在播、会话却没有任何视频：这才是需要报警的「在线但取不到流」。
        "agora.no_media_live" => (Layer::L2Protocol, "no_media_live", false),
        // Agora AP/edge 选路失败：网关临时不给节点，退避重试即可恢复，
        // 不能归到 unclassified（旧行为既不退避、也每轮刷 ERROR）。
        "agora.ap_unreachable"
        | "agora.ap_empty_body"
        | "agora.ap_bad_json"
        | "agora.no_edge"
        | "agora.join_timeout" => (Layer::L2Protocol, "agora_ap", true),
        "download_failed" => (Layer::L2Protocol, "download_failed", true),
        // BIGO 原生：连续重连拿不到帧，先重探一次区分下播与真故障。
        "native_dead" => (Layer::L2Protocol, "native_dead", true),
        // 原生 TS 封装写入失败是落盘问题，不是上游。
        "native_write" => (Layer::L3aStorage, "native_write", true),
        // L3a 热落盘。
        "store_failed" => (Layer::L3aStorage, "store_failed", true),
        "io_failed" => (Layer::L3aStorage, "io_failed", true),
        "disk_low" => (Layer::L3aStorage, "disk_low", true),
        "session_failed" => (Layer::L3aStorage, "session_failed", true),
        // L3b 冷归档。
        "artifact_missing" => (Layer::L3bArchive, "artifact_missing", false),
        "artifact_rejected" => (Layer::L3bArchive, "artifact_rejected", false),
        "unplayable" => (Layer::L3bArchive, "unplayable", false),
        "merge_failed" => (Layer::L3bArchive, "merge_failed", true),
        "artifact_commit_failed" => (Layer::L3bArchive, "artifact_commit_failed", true),
        // L4 后处理。
        "post_failed" => (Layer::L4Post, "post_failed", true),
        _ => (Layer::Infra, "unclassified", false),
    }
}

/// `SourceError` → (结束类别, 稳定错误码)。
///
/// 这是 L1 错误折成会话结束的**唯一**分类点：类别按变体给出（逐变体 `match`，
/// 编译器保证不漏），编排层不再拿码字符串反查表。
fn source_error_parts(e: &vigilrec_sources::SourceError) -> (MediaEnd, &'static str) {
    use vigilrec_sources::SourceError as E;
    match e {
        // 平台说不在播：会话正常收尾（是否真下播由上层重探确认）。
        E::Offline => (MediaEnd::StreamEnded, "offline"),
        // 鉴权失效：平台不会自愈，需人更新凭据。
        E::Auth(_) => (MediaEnd::AuthExpired, ErrCode::AuthExpired.as_str()),
        // 限流：调度侧的 180s 退避由 `orchestrator::classify_start_error` 按码
        // 精确处理（`RetryAfter`），会话层保持原有口径（面板留错误快照）。
        E::RateLimited { .. } => (MediaEnd::Fatal, "rate_limited"),
        E::Upstream(_) => (MediaEnd::Transient, "upstream"),
        E::Network(_) => (MediaEnd::Transient, "network"),
        // 未知/不支持/解密失败：确定性故障，退避无用。
        E::Unknown(_) => (MediaEnd::Fatal, "unknown"),
        E::Unsupported(_) => (MediaEnd::Fatal, "unsupported"),
        E::Decrypt(_) => (MediaEnd::Fatal, "decrypt_failed"),
    }
}

/// `SourceError` → 稳定错误码（前端按码分支，不解析中文）。
pub(super) fn source_error_code(e: &vigilrec_sources::SourceError) -> String {
    source_error_parts(e).1.to_string()
}

/// `SourceError` → 会话结束（类别 + 码 + 消息）。
///
/// `message` 由调用点给：各处原有文案（「探测失败：…」「解析失败：…」）保持不变。
pub(super) fn source_error_end(
    e: &vigilrec_sources::SourceError,
    message: impl Into<String>,
) -> StreamEnd {
    let (kind, code) = source_error_parts(e);
    StreamEnd::new(kind, code, message)
}

/// 判一个路径是不是媒体文件（后处理入队前用）。
///
/// 复用 `vigilrec_config::media_ext::MEDIA_ARTIFACTS`（与 staging 恢复扫描同一份
/// 真相源），不再各写一套：否则清单会漂移，恢复能认的产物后处理不认、或反之。
pub fn is_media_file(p: &Path) -> bool {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|e| {
            vigilrec_config::media_ext::ext_in(vigilrec_config::media_ext::MEDIA_ARTIFACTS, &e)
        })
}
