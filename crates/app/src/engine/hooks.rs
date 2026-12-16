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
    _keepalive: Option<vigilrec_sources::behavior::ProbeKeepalive>,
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
        // 需要独占长连接的平台必须在**探测之前**建好守护（规则见
        // `sources::behavior`）；不需要的平台返回 None，零成本。
        ProbeGuard {
            _keepalive: vigilrec_sources::behavior::acquire_probe_guard(ctx, url).await,
        }
    }

    fn start_gate_ms(&self, platform: &str, base_ms: i64) -> i64 {
        // 平台特例统一由 `sources::behavior` 声明（FC2 并发 control WS 上限）。
        vigilrec_sources::behavior::startup_gate_ms(platform, base_ms)
    }

    fn zero_fragment_end(&self, platform: &str) -> (&'static str, MediaEnd) {
        // 自愈型空片错误码由平台行为声明给出；默认 `no_media_live` 致命。
        match vigilrec_sources::behavior::zero_fragment_transient_code(platform) {
            Some(code) => (code, MediaEnd::Transient),
            None => ("no_media_live", MediaEnd::Fatal),
        }
    }
}
