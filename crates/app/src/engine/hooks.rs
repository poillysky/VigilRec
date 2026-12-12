//! 阶段 Hook：平台差异通过实现 [`StageHooks`] 注入，录制主链不出现平台名。
//!
//! 主链（`engine/run/*`）只按阶段调用 Hook，不判断具体平台；「某平台在探测前
//! 要独占长连接」「某平台启动闸门要拉长」这类规则全部落在本文件的实现里。
//! 新增一条跨阶段平台行为 = 实现/扩展本 trait，不需要改 `engine/run`。

use super::*;

/// 探测前建立的独占连接守护。
///
/// 只做「存活到本场结束」这一件事，主链拿到后原样持有，不关心内部是什么连接。
#[derive(Default)]
pub(crate) struct ProbeGuard {
    /// 只靠 Drop 维持连接存活，主链不读它（下划线前缀表明「持有即全部语义」）。
    _keepalive: Option<vigilrec_sources::adapters::fc2_ws_keepalive::Fc2Keepalive>,
}

impl ProbeGuard {
    fn none() -> Self {
        Self { _keepalive: None }
    }
}

/// 一次 run 内可插拔的阶段行为。
///
/// 默认实现全部是「什么都不做」，所以新增 Hook 不会改变既有语义；有平台差异
/// 时才覆盖对应方法。
#[async_trait]
pub(crate) trait StageHooks: Send + Sync {
    /// 探测前：需要长连接独占的平台在这里先建好，返回的 guard 存活到本场结束。
    async fn before_probe(&self, _ctx: &AdapterCtx, _url: &str) -> ProbeGuard {
        ProbeGuard::none()
    }

    /// 同平台启动闸门的实际间隔（毫秒）。平台可抬高，默认沿用配置值。
    fn start_gate_ms(&self, _platform: &str, base_ms: i64) -> i64 {
        base_ms
    }

    /// 起录一帧未录到时用的（错误码, 结束类别）。默认按「可能真下播」处理。
    ///
    /// 类别必须由这里一并给出：它是该错误码的**产生点**，比事后按码字符串
    /// 反查更可靠（新增平台码时不会漏分类）。
    fn zero_fragment_end(&self, _platform: &str) -> (&'static str, MediaEnd) {
        ("no_media_live", MediaEnd::Fatal)
    }

    /// 探测完成（拿到在播/离线结论后）。
    fn on_probe(&self, _room_id: &str, _probe: &vigilrec_sources::Probe) {}

    /// 某一分片封口并写入台账之后。
    fn on_part_sealed(&self, _room_id: &str, _sealed: &vigilrec_contract::PartSealed) {}

    /// 取流阶段正常收工、拿到 [`Recorded`] 之后（归档之前）。
    fn on_run_end(&self, _room_id: &str, _recorded: &Recorded) {}

    /// 产物已落库、后处理即将开始。
    fn on_artifact_ready(&self, _room_id: &str, _ready: &ArtifactReady) {}
}

/// 内置平台规则（当前只有 FC2）。
pub(crate) struct DefaultStageHooks;

#[async_trait]
impl StageHooks for DefaultStageHooks {
    async fn before_probe(&self, ctx: &AdapterCtx, url: &str) -> ProbeGuard {
        // FC2：control WS 守护必须在**探测之前**建立。probe 内部
        // （`stream_missing`→`fetch_playlist`）若此时无守护会自开一条短 control WS、
        // 拿到即关；紧接着 resolve/acquire 再开第二条 WS，两条同 cookie 的 control
        // WS 并发重叠 → 服务端按多连接（4512）互踢，或给后来者「陪跑死 token」
        // （master 200、子清单/分片全 403）。先 acquire 守护，probe/resolve 全程复用
        // 守护独占的 WS，从探测起就不打架。非 fc2 平台内部返回 None，零成本。
        ProbeGuard {
            _keepalive:
                vigilrec_sources::adapters::fc2_ws_keepalive::Fc2Keepalive::acquire_for_url(
                    ctx, url,
                )
                .await,
        }
    }

    fn start_gate_ms(&self, platform: &str, base_ms: i64) -> i64 {
        // FC2 单 Cookie 并发 control WS 有上限（超限者拿「陪跑死 token」→ 子清单/
        // 分片全 403）。即便闸门把那场挡进排队，冷启时若多场同时逼近 `Recording`，
        // 排队者紧接着获准、再同时进入，仍会短时超上限产生头几秒 403 瞬态。故对
        // fc2 额外抬高启动间隔，让各房像真实观战一样「一个一个」拉开进入录制。
        if platform == "fc2" {
            base_ms.max(vigilrec_sources::adapters::fc2_ws_keepalive::FC2_MIN_START_GAP_MS)
        } else {
            base_ms
        }
    }

    fn zero_fragment_end(&self, platform: &str) -> (&'static str, MediaEnd) {
        // FC2 死 token 是**自愈型瞬时错误**：起录撞上并发 control WS 的陪跑死
        // token，子清单/分片全 403，但退避后再起录通常就拿到活 token 成功。用独立码
        // `fc2.dead_token` 走软失败通道（面板只显示 Backoff、只打 WARN、不写红字
        // PermanentError、不触发 5 分钟离线冷却）。其它平台沿用 `no_media_live`。
        if platform == "fc2" {
            ("fc2.dead_token", MediaEnd::Transient)
        } else {
            ("no_media_live", MediaEnd::Fatal)
        }
    }
}
