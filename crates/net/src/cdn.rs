//! CDN 两阶段竞速 + 节点级首选 TLD 记忆（L2-4 / L2-5）。
//!
//! 逐项对齐 `refs/StripchatRecorder/backend/src/platform/stripchat/cdn.rs` 的
//! `cdn_get` 范式，但把平台相关部分（TLD 集合、Referer）抽成构造参数，供任意
//! 多 TLD CDN 平台复用（stripchat 的 `doppiocdn.{com,media,net,org,live}` 是首个
//! 用户）。
//!
//! ## 为什么要两阶段
//!
//! 单一"全 TLD 竞速"在源 TLD 被黑洞时会白等：连接超时 21-30s，而直播分片在
//! 清单窗口内只活 30-60s——等它超时，窗口已经滑过多条分片。所以：
//!
//! 1. **阶段 1（4s）**：源 URL 与该节点**首选 TLD** 改写两条腿并发。首选 TLD
//!    是上次竞速的胜者记录，命中可绕开被干扰的源 TLD。**被超时砍断 ≠ 判负**：
//!    未应答的源腿在阶段 2 重新参选一次。
//! 2. **阶段 2（12s）**：其余 TLD 候选（形态感知改写）+ 源重试腿。12s 上限是
//!    因为判负必须快。
//! 3. **阶段 3（ECH 兜底）**：直连**全部失败**后才对同样的候选 URL 逐条经 ECH
//!    通道重试（对齐 refs `cdn_get`：直连优先，ECH 只在无路可走时）。
//!
//! ## 三条不能随手改的不变量
//!
//! - **拒空体**：`.media` 边缘对未同步分片回 `200 Content-Length: 0` 而不是
//!   404，当成功收下会写出空分片（坏片）。`usable()` 必须同时要求 2xx 与
//!   `content_length != Some(0)`。
//! - **404 仲裁**：单腿 404 可能只是边缘未同步。只有 ≥2 条腿明确 404 且**无
//!   一条非 404** 才判"资源不存在"；其余情况是"全灭"，要带逐腿错误上报。
//! - **ECH 只在直连全灭后兜底**：钉 CF 任播 IP 会绕开 CDN 地理调度，直连成功
//!   时绝不使用 ECH；ECH 腿的失败也不参与 404 仲裁（否则一条 ECH 网络错误会
//!   把已成立的"资源不存在"降级成"全灭"）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::ech::EchClients;
use crate::{Headers, HttpClient, HttpResponse};

/// 阶段 1（首轮直取 + 首选 TLD 腿）最长等待。
pub const FIRST_TRY_TIMEOUT: Duration = Duration::from_secs(4);
/// 阶段 2（兜底全 TLD 竞速）收集上限。
pub const RACE_COLLECT_TIMEOUT: Duration = Duration::from_secs(12);
/// 判「资源不存在」所需的最少明确 404 腿数。
pub const NOT_FOUND_QUORUM: usize = 2;
/// 阶段 3（ECH 兜底）整体预算：分片窗口 30-60s，两阶段已占 16s，这里再给 8s。
pub const ECH_FALLBACK_TIMEOUT: Duration = Duration::from_secs(8);
/// 阶段 3 单条候选的上限：ECH 客户端已钉好 IP、连接池预热，慢的通常是死通道，
/// 卡满整阶段等于让后面的候选没机会参选。
pub const ECH_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

/// CDN 请求失败的两类结局。
///
/// 调用方必须区分：`NotFound` 是**正常现象**（最后一条分片还没发布完 / 已被
/// 逐出），不该打错误日志、也不该触发源降级；`AllFailed` 才是真故障。
#[derive(Debug, thiserror::Error)]
pub enum CdnError {
    /// ≥2 腿明确 404 且无一条非 404。
    #[error("资源不存在: {0}")]
    NotFound(String),
    /// 所有腿都失败（逐腿错误见 `errors`）。
    #[error("全部 CDN 腿失败 → {url}（{errors:?}）")]
    AllFailed {
        url: String,
        errors: Vec<(String, String)>,
    },
    /// 请求本身没发出去（构造/发送层错误）。
    #[error("请求失败: {0}")]
    Request(String),
}

/// 竞速腿的传输层。
///
/// `wreq::Client` 是 L2 直连/ECH 腿的原生形态；`Shared` 让 L1 通过
/// [`HttpClient`] 注入已按腿装配的客户端（代理、指纹、限流都在里面），
/// 这样 `CdnRacer` 才能在 stripchat 这类生产路径里复用，而不是在适配器里
/// 再写第二份竞速。
#[derive(Clone)]
pub enum CdnHttp {
    Wreq(wreq::Client),
    Shared(Arc<dyn HttpClient>),
}

impl From<wreq::Client> for CdnHttp {
    fn from(client: wreq::Client) -> Self {
        Self::Wreq(client)
    }
}

impl From<Arc<dyn HttpClient>> for CdnHttp {
    fn from(client: Arc<dyn HttpClient>) -> Self {
        Self::Shared(client)
    }
}

/// 一条多 TLD 竞速候选（TLD 标签 + 改写后的完整 URL）。
///
/// 调用方按自己的选路顺序给出候选；`CdnRacer` 只负责两阶段抢答，不再替平台
/// 猜 URL 形态。节点级首选 TLD 记忆仍由 `CdnRacer` 持有。
#[derive(Debug, Clone)]
pub struct CdnCandidate {
    pub tld: String,
    pub url: String,
}

impl CdnCandidate {
    pub fn new(tld: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            tld: tld.into(),
            url: url.into(),
        }
    }
}

/// 胜出腿的结果（平台侧据此把耗时回喂给选路器）。
#[derive(Debug, Clone)]
pub struct RaceWin {
    pub tld: String,
    pub elapsed_ms: u64,
    pub response: HttpResponse,
}

/// 一个已读完体的响应（`content_length` 在读体前捕获——空 200 判据要用它）。
#[derive(Debug, Clone)]
struct Got {
    status: u16,
    /// 响应头里的 Content-Length（读体前捕获）。
    content_length: Option<u64>,
    body: Vec<u8>,
    headers: Headers,
}

impl Got {
    /// 从共享 HTTP 客户端的响应构造；`Content-Length` 从响应头还原。
    fn from_http(r: HttpResponse) -> Self {
        let content_length = r
            .header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok());
        let HttpResponse {
            status,
            body,
            headers,
        } = r;
        Self {
            status,
            content_length,
            body,
            headers,
        }
    }

    /// 2xx 且非空才算可用（见模块注释「拒空体」）。
    fn usable(&self) -> bool {
        (200..300).contains(&self.status) && self.content_length != Some(0) && !self.body.is_empty()
    }

    fn into_http(self) -> HttpResponse {
        HttpResponse {
            status: self.status,
            body: self.body,
            headers: self.headers,
        }
    }

    /// 失败响应的描述：空 200 与真实错误码要能分开看（排障关键）。
    fn describe(&self) -> String {
        if (200..300).contains(&self.status) {
            format!("HTTP {} (empty body)", self.status)
        } else {
            format!("HTTP {}", self.status)
        }
    }
}

/// 把 wreq 响应读成 [`Got`]（先取 Content-Length，再读体）。
async fn read_got(r: wreq::Response) -> Result<Got, String> {
    let status = r.status().as_u16();
    let content_length = r.content_length();
    let mut headers: Headers = Vec::new();
    for (k, v) in r.headers().iter() {
        headers.push((k.as_str().to_string(), v.to_str().unwrap_or("").to_string()));
    }
    let body = r
        .bytes()
        .await
        .map_err(|e| crate::format_send_error(&e))?
        .to_vec();
    Ok(Got {
        status,
        content_length,
        body,
        headers,
    })
}

/// 竞速累计器：跨阶段共享的判决状态。
///
/// 放在 async 块**外面**——超时截断时已应答腿的记录不丢，这是阶段 1/2 共同的
/// 不变量。
#[derive(Debug, Default)]
struct Verdict {
    /// 是否所有已应答失败都是 404（出现网络错误或其他状态码即 false）。
    all_not_found: bool,
    /// 明确回答 404 的腿数。
    not_found_hits: usize,
    /// 逐腿错误（label, 描述）。
    errors: Vec<(String, String)>,
}

impl Verdict {
    fn new() -> Self {
        Self {
            all_not_found: true,
            not_found_hits: 0,
            errors: Vec::new(),
        }
    }

    /// 记录一条失败的腿。
    fn failed(&mut self, label: String, status: Option<u16>, err: Option<String>) {
        match (status, err) {
            (Some(s), _) if s == 404 => {
                self.not_found_hits += 1;
                self.errors.push((label, format!("HTTP {s}")));
            }
            (Some(s), _) => {
                self.all_not_found = false;
                self.errors.push((label, format!("HTTP {s}")));
            }
            (None, Some(e)) => {
                self.all_not_found = false;
                self.errors.push((label, e));
            }
            (None, None) => {}
        }
    }

    /// 终判：够 quorum 且无一条非 404 → NotFound。
    fn is_not_found(&self) -> bool {
        self.all_not_found && self.not_found_hits >= NOT_FOUND_QUORUM
    }
}

/// 可克隆的直连腿句柄：传输层 + 请求头 + 固定 Referer。
///
/// 单独成类型是为了让 `JoinSet::spawn` 拿到 `'static` 的 owned 值——竞速任务
/// 必须能脱离 `&self` 存活，否则超时截断与 abort 都无从谈起。
#[derive(Clone)]
struct Leg {
    transport: CdnHttp,
    headers: Headers,
    referer: Option<String>,
}

impl Leg {
    async fn get(&self, url: &str) -> Result<Got, String> {
        let mut headers = self.headers.clone();
        if let Some(r) = &self.referer {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("referer"))
            {
                headers.push(("referer".into(), r.clone()));
            }
        }
        match &self.transport {
            CdnHttp::Wreq(client) => {
                let mut req = client.get(url);
                for (k, v) in &headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                let resp = req.send().await.map_err(|e| crate::format_send_error(&e))?;
                read_got(resp).await
            }
            CdnHttp::Shared(http) => {
                let r = http
                    .get(url, &headers)
                    .await
                    .map_err(|e| crate::format_send_error(&e))?;
                Ok(Got::from_http(r))
            }
        }
    }
}

/// CDN 请求器：一条 CDN 代理腿 + 可选 ECH 通道 + 节点级首选 TLD 记忆。
/// `fetch_playlist` 与 `fetch_segment` 共用同一实例（首选 TLD 因此跨清单/
/// 分片请求生效）。
pub struct CdnRacer {
    http: CdnHttp,
    ech: Option<EchClients>,
    /// 该平台的多 TLD 全集（首项为默认/常见源 TLD）。
    tlds: Vec<String>,
    /// 固定 Referer（CDN 常校验来源）。
    referer: Option<String>,
    /// node_id → 上次竞速胜出的 TLD。
    preferred: Arc<Mutex<HashMap<String, String>>>,
}

impl CdnRacer {
    /// 构造请求器。接受原生 `wreq::Client` 或 L1 注入的 `Arc<dyn HttpClient>`；
    /// `tlds` 为空时退化为"单腿直取"（不做竞速）。
    pub fn new<C: Into<CdnHttp>>(client: C, ech: Option<EchClients>, tlds: Vec<String>) -> Self {
        Self {
            http: client.into(),
            ech,
            tlds,
            referer: None,
            preferred: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 设置固定 Referer。
    pub fn with_referer(mut self, referer: impl Into<String>) -> Self {
        self.referer = Some(referer.into());
        self
    }

    /// 节点级首选 TLD 快照（供持久化，重启后 `restore` 继续累积）。
    pub fn snapshot(&self) -> HashMap<String, String> {
        self.preferred.lock().clone()
    }

    /// 恢复首选 TLD 快照（导入失败不该影响运行——调用方自行吞掉类型错误）。
    pub fn restore(&self, map: HashMap<String, String>) {
        *self.preferred.lock() = map;
    }

    /// 取某节点的首选 TLD。
    pub fn preferred_tld(&self, node_id: &str) -> Option<String> {
        self.preferred.lock().get(node_id).cloned()
    }

    /// 请求一个 CDN URL（清单或分片共用），返回首个可用响应。
    ///
    /// 非 CDN 主机（URL 不含任何已知 TLD）直接单腿请求——竞速对它们没有意义。
    pub async fn get(&self, url: &str) -> Result<HttpResponse, CdnError> {
        let src_tld = match self.tlds.iter().find(|t| url.contains(t.as_str())) {
            Some(t) => t.clone(),
            None => {
                let got = self.leg(url).await.map_err(CdnError::Request)?;
                if got.usable() {
                    return Ok(got.into_http());
                }
                return Err(CdnError::AllFailed {
                    url: url.to_string(),
                    errors: vec![("direct".to_string(), got.describe())],
                });
            }
        };

        let node_id = extract_node_id(url, &src_tld).unwrap_or_else(|| "unknown".to_string());
        let preferred = self
            .preferred_tld(&node_id)
            .filter(|t| *t != src_tld && self.tlds.iter().any(|x| x == t));

        let mut candidates = Vec::with_capacity(self.tlds.len());
        candidates.push(CdnCandidate::new(src_tld.clone(), url.to_string()));
        if let Some(tld) = preferred {
            let cand = rewrite_for_tld(url, &src_tld, &tld);
            candidates.push(CdnCandidate::new(tld, cand));
        }
        for (tld, cand) in tld_candidates(url, &src_tld, &self.tlds) {
            if !candidates.iter().any(|c| c.tld == tld) {
                candidates.push(CdnCandidate::new(tld, cand));
            }
        }

        let empty_headers: Headers = Vec::new();
        let win = self
            .race(&candidates, &empty_headers, |_tld, res, _elapsed_ms| {
                res.is_ok()
            })
            .await?;
        Ok(win.response)
    }

    /// 对调用方给出的 TLD 候选执行两阶段竞速。
    ///
    /// 阶段 1（4s）只打首选两条腿；阶段 2（12s）打全部未决腿并给每条候选挂
    /// 延迟 2s 的 ECH 腿。`judge` 在每条腿落地时被调用：可用响应返回 `true`
    /// 即胜出，平台侧可在这里做 body 校验和选路器回喂。404 仲裁规则不变：
    /// 至少两条纯 404 且无任何非 404 应答才判 NotFound。
    pub async fn race<F>(
        &self,
        candidates: &[CdnCandidate],
        headers: &Headers,
        mut judge: F,
    ) -> Result<RaceWin, CdnError>
    where
        F: FnMut(&str, Result<&HttpResponse, &str>, u64) -> bool,
    {
        if candidates.is_empty() {
            return Err(CdnError::Request("CDN 竞速候选为空".into()));
        }

        let fallback_url = &candidates[0].url;
        let node_id = extract_node_id(fallback_url, &candidates[0].tld)
            .unwrap_or_else(|| "unknown".to_string());
        let mut verdict = Verdict::new();
        let mut settled: HashSet<usize> = HashSet::new();

        // 阶段 1：首选 TLD（记忆优先，否则调用方排序的第二条）+ 源腿。
        let mut head = vec![0usize];
        if let Some(pref) = self.preferred_tld(&node_id) {
            if let Some(pos) = candidates
                .iter()
                .position(|c| c.tld == pref && c.tld != candidates[0].tld)
            {
                head.push(pos);
            }
        }
        if head.len() == 1 && candidates.len() > 1 {
            head.push(1);
        }

        let leg = self.leg_handle(headers);
        let mut first = tokio::task::JoinSet::new();
        for idx in head {
            let cand = candidates[idx].clone();
            let leg = leg.clone();
            first.spawn(async move {
                let started = vigilrec_config::clock::mono();
                let got = leg.get(&cand.url).await;
                (cand.tld, got, started.elapsed().as_millis() as u64, idx)
            });
        }

        let mut hit: Option<(String, Got, u64)> = None;
        {
            let collect = async {
                while let Some(joined) = first.join_next().await {
                    let Ok((label, res, elapsed, idx)) = joined else {
                        continue;
                    };
                    settled.insert(idx);
                    if let Some(accepted) =
                        self.settle_leg(&label, res, elapsed, &mut verdict, &mut judge)
                    {
                        hit = Some((accepted.0, accepted.1, elapsed));
                        return;
                    }
                }
            };
            let _ = tokio::time::timeout(FIRST_TRY_TIMEOUT, collect).await;
            first.abort_all();
        }
        if let Some((tld, got, elapsed)) = hit {
            self.note_tld_win(&node_id, &tld, &candidates[0].tld);
            return Ok(RaceWin {
                tld,
                elapsed_ms: elapsed,
                response: got.into_http(),
            });
        }

        // 阶段 2：全 TLD 兜底。阶段 1 已明确失败的腿不重发；被超时砍断的腿
        // 仍在候选里，会重新参选一次（与阶段 1 的「超时不等于判负」一致）。
        // 这里**只有直连腿**：ECH 是阶段 3 的兜底，不参与本阶段（直连健康时
        // 一秒流量都不该走 ECH）。
        let mut tasks = tokio::task::JoinSet::new();
        for (idx, cand) in candidates.iter().enumerate() {
            if settled.contains(&idx) {
                continue;
            }
            let leg = leg.clone();
            let cand = cand.clone();
            tasks.spawn(async move {
                let started = vigilrec_config::clock::mono();
                let got = leg.get(&cand.url).await;
                (cand.tld, got, started.elapsed().as_millis() as u64)
            });
        }

        let mut hit: Option<(String, Got, u64)> = None;
        {
            let collect = async {
                while let Some(joined) = tasks.join_next().await {
                    let Ok((label, res, elapsed)) = joined else {
                        continue;
                    };
                    if let Some(accepted) =
                        self.settle_leg(&label, res, elapsed, &mut verdict, &mut judge)
                    {
                        hit = Some((accepted.0, accepted.1, elapsed));
                        return;
                    }
                }
            };
            let _ = tokio::time::timeout(RACE_COLLECT_TIMEOUT, collect).await;
            tasks.abort_all();
        }
        if let Some((tld, got, elapsed)) = hit {
            self.note_tld_win(&node_id, &tld, &candidates[0].tld);
            return Ok(RaceWin {
                tld,
                elapsed_ms: elapsed,
                response: got.into_http(),
            });
        }

        // 阶段 3：ECH 兜底。**直连全部候选都失败之后**才对同样的候选 URL 逐条
        // 经 ECH 通道重试——钉 CF 任播 IP 会绕开 CDN 地理调度，直连成功时绝不
        // 使用 ECH（对齐 refs `cdn_get` 的「直连优先、ECH 只在无路可走时」）。
        // 404 仲裁成立时也照样兜底一次：ECH 通道可能落上另一批边缘。
        if let Some(ech) = self.ech.as_ref() {
            let targets: Vec<(String, String, String)> = candidates
                .iter()
                .filter_map(|c| {
                    crate::profile::https_host(&c.url)
                        .map(|host| (c.tld.clone(), host, c.url.clone()))
                })
                .collect();
            if let Some((tld, got, elapsed)) = self.ech_fallback(ech, &targets, &mut judge).await {
                self.note_tld_win(&node_id, &tld, &candidates[0].tld);
                return Ok(RaceWin {
                    tld,
                    elapsed_ms: elapsed,
                    response: got.into_http(),
                });
            }
        }

        if verdict.is_not_found() {
            return Err(CdnError::NotFound(fallback_url.to_string()));
        }
        for (tld, err) in &verdict.errors {
            tracing::debug!(tld = %tld, error = %err, "cdn.tldFailed");
        }
        Err(CdnError::AllFailed {
            url: fallback_url.to_string(),
            errors: verdict.errors,
        })
    }

    /// 阶段 3：对给定目标逐条经 ECH 通道重试（直连已全灭）。
    ///
    /// `targets` = `(TLD 标签, 主机名, URL)`；主机名由调用方按 `https_host`
    /// 过滤后给出（ECH 只对 https 域名有意义）。拿不到通道的候选直接跳过
    /// （不参选，也不进错误清单——用 base 重发一遍已失败的直连只是浪费）。
    ///
    /// 结果反馈与 API 腿同一套语义：5xx → 该主机降级回普通连接；403 → 驱逐
    /// 条目重掷边缘；连接层失败 → 驱逐条目。ECH 腿的失败**不参与 404 仲裁**
    /// （仲裁结论在直连阶段已定），只作错误明细。
    async fn ech_fallback<F>(
        &self,
        ech: &EchClients,
        targets: &[(String, String, String)],
        judge: &mut F,
    ) -> Option<(String, Got, u64)>
    where
        F: FnMut(&str, Result<&HttpResponse, &str>, u64) -> bool,
    {
        let deadline = vigilrec_config::clock::mono() + ECH_FALLBACK_TIMEOUT;
        for (tld, host, url) in targets {
            let remaining = deadline.saturating_duration_since(vigilrec_config::clock::mono());
            if remaining.is_zero() {
                // 预算耗尽：剩下的候选没机会了，按全灭上报（直连结论已定）
                break;
            }
            // 取通道也计入阶段预算：冷启动要走 DoH + 探活（10-20s），不能把兜底
            // 阶段挂死；被砍断的借用仍在后台继续跑，下一次请求直接命中。
            let client = match tokio::time::timeout(remaining, ech.ech_client_for(host)).await {
                Ok(Some(c)) => c,
                _ => continue,
            };
            let budget = deadline
                .saturating_duration_since(vigilrec_config::clock::mono())
                .min(ECH_ATTEMPT_TIMEOUT);
            if budget.is_zero() {
                break;
            }
            let label = format!("{tld}+ech");
            let started = vigilrec_config::clock::mono();
            let got =
                match tokio::time::timeout(budget, ech_get(&client, url, self.referer.as_deref()))
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err(format!("ECH 超时（{}ms）", budget.as_millis())),
                };
            let elapsed = started.elapsed().as_millis() as u64;
            match &got {
                Ok(g) if g.status >= 500 => ech.note_server_error(host).await,
                Ok(g) if g.status == 403 => {
                    ech.note_forbidden(host).await;
                }
                // 只有连接层失败才驱逐条目（超时等不动缓存，与 API 腿同一判据）
                Err(e) if e.to_ascii_lowercase().contains("connect") => ech.evict(host).await,
                _ => {}
            }
            match got {
                Ok(got) if got.usable() => {
                    let http = got.clone().into_http();
                    if judge(&label, Ok(&http), elapsed) {
                        return Some((tld.clone(), got, elapsed));
                    }
                }
                Ok(got) => {
                    let desc = got.describe();
                    judge(&label, Err(&desc), elapsed);
                    tracing::debug!(tld = %label, error = %desc, "cdn.echLegFailed");
                }
                Err(e) => {
                    judge(&label, Err(&e), elapsed);
                    tracing::debug!(tld = %label, error = %e, "cdn.echLegFailed");
                }
            }
        }
        None
    }

    /// 把一条已落地的腿交给调用方判定；返回 `Some((tld, got))` 表示胜出。
    fn settle_leg<F>(
        &self,
        label: &str,
        res: Result<Got, String>,
        elapsed_ms: u64,
        verdict: &mut Verdict,
        judge: &mut F,
    ) -> Option<(String, Got)>
    where
        F: FnMut(&str, Result<&HttpResponse, &str>, u64) -> bool,
    {
        match res {
            Ok(got) if got.usable() => {
                let http = got.clone().into_http();
                if judge(label, Ok(&http), elapsed_ms) {
                    return Some((label.to_string(), got));
                }
                verdict.failed(label.to_string(), Some(got.status), None);
            }
            Ok(got) => {
                let desc = got.describe();
                judge(label, Err(&desc), elapsed_ms);
                verdict.failed(label.to_string(), Some(got.status), None);
            }
            Err(e) => {
                judge(label, Err(&e), elapsed_ms);
                verdict.failed(label.to_string(), None, Some(e));
            }
        }
        None
    }

    /// 抓一个播放列表文本。
    pub async fn fetch_playlist(&self, url: &str) -> Result<String, CdnError> {
        let got = self.get(url).await?;
        String::from_utf8(got.body).map_err(|e| CdnError::Request(format!("清单非 UTF-8: {e}")))
    }

    /// 抓一个分片的原始字节。
    pub async fn fetch_segment(&self, url: &str) -> Result<Vec<u8>, CdnError> {
        Ok(self.get(url).await?.body)
    }

    /// 一条直连腿：带上请求头及 Referer 发 GET 并读体。
    async fn leg(&self, url: &str) -> Result<Got, String> {
        let headers: Headers = Vec::new();
        self.leg_handle(&headers).get(url).await
    }

    /// 取出可 `'static` 克隆的腿句柄（`JoinSet::spawn` 需要 owned 值）。
    fn leg_handle(&self, headers: &Headers) -> Leg {
        Leg {
            transport: self.http.clone(),
            headers: headers.clone(),
            referer: self.referer.clone(),
        }
    }

    /// 记录节点胜出的 TLD（与缓存不同才打 debug 并更新）。
    fn note_tld_win(&self, node_id: &str, winner: &str, src_tld: &str) {
        let mut map = self.preferred.lock();
        let prev = map.get(node_id).cloned();
        if prev.as_deref() != Some(winner) {
            tracing::debug!(
                node = %node_id,
                from = prev.as_deref().unwrap_or(src_tld),
                to = %winner,
                "cdn.tldChanged"
            );
            map.insert(node_id.to_string(), winner.to_string());
        }
    }
}

/// 经 ECH 通道发一次 GET（失败时返回可读错误串）。
async fn ech_get(client: &wreq::Client, url: &str, referer: Option<&str>) -> Result<Got, String> {
    let mut req = client.get(url);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    let resp = req.send().await.map_err(|e| crate::format_send_error(&e))?;
    read_got(resp).await
}

/// 从 CDN URL 提取节点 ID：优先取 media-hls 路径里的 `b-hls-{node}` 段
/// （节点语义在路径里——`media-hls.{tld}/b-hls-{n}/...` 与
/// `b-hls-{n}.doppiocdn.live` 共享同一节点键，首选 TLD 记录因此真正**按节点**
/// 生效）；形态不匹配时回退主机名首段。
pub fn extract_node_id(url: &str, _src_tld: &str) -> Option<String> {
    if let Some((node, _)) = parse_media_url(url) {
        return Some(node);
    }
    let host = url
        .split("//")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    // edge-hls.{tld}/hls/{model_id}/... —— 同一 model 的所有档位共享节点记忆；
    // 否则会退化成公共 host 首段 "edge-hls"。
    if host.starts_with("edge-hls") {
        let segments: Vec<&str> = url.split('/').filter(|s| !s.is_empty()).collect();
        // https: / edge-hls.xxx / hls / {model_id} / ...
        if let Some(model) = segments.get(3) {
            return Some(format!("edge-{model}"));
        }
    }
    let first = host.split('.').next().unwrap_or("");
    if first.is_empty() || first == "unknown" {
        None
    } else {
        Some(first.to_string())
    }
}

/// 解析 media-hls 系 URL 为 (`b-hls-{node}`, `{rest}`)：
///
/// - `media-hls.{tld}/b-hls-{node}/{rest}`（.com/.media/.net/.org 形态）
/// - `b-hls-{node}.doppiocdn.live/hls/{rest}`（.live 节点子域形态）
///
/// 两种之外返回 `None`。
pub fn parse_media_url(url: &str) -> Option<(String, String)> {
    let (_, host, path) = crate::urlx::split_url(url)?;
    // .live 节点子域形态优先（host 前缀更具体）
    if let Some(node) = host
        .strip_suffix(".doppiocdn.live")
        .and_then(|rest| rest.strip_prefix("b-hls-"))
    {
        if let Some(tail) = path.strip_prefix("/hls/") {
            return Some((format!("b-hls-{node}"), tail.to_string()));
        }
    }
    // media-hls.{tld}/b-hls-{node}/{rest}
    if host.contains("media-hls.") {
        if let Some(tail) = path.strip_prefix("/b-hls-") {
            if let Some((node, rest)) = tail.split_once('/') {
                return Some((format!("b-hls-{node}"), rest.to_string()));
            }
        }
    }
    None
}

/// 把 URL 按形态感知规则改写到目标 TLD（首轮「首选 TLD」腿与兜底竞速共用）。
///
/// **朴素 replace 会造出不存在的主机**（`media-hls.doppiocdn.live`、
/// `b-hls-{n}.doppiocdn.net`），所以两种语法必须互转。
pub fn rewrite_for_tld(url: &str, src_tld: &str, target_tld: &str) -> String {
    match parse_media_url(url) {
        Some((node, rest)) if target_tld == "doppiocdn.live" => {
            format!("https://{node}.doppiocdn.live/hls/{rest}")
        }
        Some((node, rest)) => format!("https://media-hls.{target_tld}/{node}/{rest}"),
        None => url.replace(src_tld, target_tld),
    }
}

/// 生成 `src_tld` 之外各 TLD 的候选 `(TLD, URL)`。
pub fn tld_candidates(url: &str, src_tld: &str, tlds: &[String]) -> Vec<(String, String)> {
    tlds.iter()
        .filter(|t| t.as_str() != src_tld)
        .map(|t| (t.clone(), rewrite_for_tld(url, src_tld, t)))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tlds() -> Vec<String> {
        [
            "doppiocdn.com",
            "doppiocdn.media",
            "doppiocdn.net",
            "doppiocdn.org",
            "doppiocdn.live",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    /// 本地明文 HTTP 桩：固定回 200 + body，并统计收到的 TCP 连接数。
    ///
    /// 单测没法自建 TLS 证书，所以「ECH 是否参选」用连接数判定：只要 ECH 腿
    /// 起跑，桩一定先收到一条连接（TLS 握手失败也在计数之后）。
    fn stub_server(body: &'static str, hits: Arc<std::sync::atomic::AtomicUsize>) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        port
    }

    /// 一条「已探活通过」的 ECH 通道：客户端把桩主机钉到本地明文桩端口。
    async fn ech_with_ready_channel(port: u16) -> crate::ech::EchClients {
        let ech_client = wreq::Client::builder()
            .no_proxy()
            .resolve_to_addrs(
                "media-hls.doppiocdn.com",
                [std::net::SocketAddr::from(([127, 0, 0, 1], port))],
            )
            .build()
            .unwrap();
        let base = wreq::Client::builder().build().unwrap();
        let ech = crate::ech::EchClients::new(base.clone(), move |_t| Ok(base.clone()))
            .with_hosts(["doppiocdn.com".to_string()]);
        ech.seed_ready("media-hls.doppiocdn.com", ech_client).await;
        ech
    }

    /// 假 CDN 直连腿：固定返回给定结果（不连网）。
    struct FakeHttp {
        result: Result<String, String>,
        calls: std::sync::atomic::AtomicUsize,
    }

    fn fake_http(result: Result<String, String>) -> Arc<dyn HttpClient> {
        Arc::new(FakeHttp {
            result,
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[async_trait::async_trait]
    impl HttpClient for FakeHttp {
        async fn get(
            &self,
            _url: &str,
            _headers: &Headers,
        ) -> Result<HttpResponse, crate::NetError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.result {
                Ok(body) => Ok(HttpResponse {
                    status: 200,
                    body: body.clone().into_bytes(),
                    headers: Vec::new(),
                }),
                Err(e) => Err(crate::NetError::Request(e.clone())),
            }
        }

        async fn post(
            &self,
            url: &str,
            headers: &Headers,
            _body: Vec<u8>,
        ) -> Result<HttpResponse, crate::NetError> {
            self.get(url, headers).await
        }

        async fn head(&self, _url: &str, _headers: &Headers) -> Result<u16, crate::NetError> {
            Ok(404)
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &Headers,
            _sink: &mut (dyn crate::ChunkSink + Send),
        ) -> Result<crate::StreamHead, crate::NetError> {
            Err(crate::NetError::Request("fake".into()))
        }
    }

    /// 超时参数必须保持"判负要快"的量级：直播分片窗口只有 30-60s。
    #[test]
    fn timeouts_stay_within_segment_window() {
        assert_eq!(FIRST_TRY_TIMEOUT.as_secs(), 4);
        assert_eq!(RACE_COLLECT_TIMEOUT.as_secs(), 12);
        assert_eq!(ECH_FALLBACK_TIMEOUT.as_secs(), 8);
        assert_eq!(ECH_ATTEMPT_TIMEOUT.as_secs(), 3);
        assert_eq!(NOT_FOUND_QUORUM, 2);
        // 两阶段总预算必须远小于分片窗口下限（30s）
        const { assert!(FIRST_TRY_TIMEOUT.as_secs() + RACE_COLLECT_TIMEOUT.as_secs() < 30) };
        // 加上 ECH 兜底也不能超出分片窗口下限：超了就等于分片必过期
        const {
            assert!(
                FIRST_TRY_TIMEOUT.as_secs()
                    + RACE_COLLECT_TIMEOUT.as_secs()
                    + ECH_FALLBACK_TIMEOUT.as_secs()
                    < 30
            )
        };
        // 单条 ECH 候选必须能在兜底阶段里跑完至少一轮
        const { assert!(ECH_ATTEMPT_TIMEOUT.as_secs() <= ECH_FALLBACK_TIMEOUT.as_secs()) };
    }

    /// 直连成功时**绝不动用 ECH**（钉 CF 任播 IP 会绕开 CDN 地理调度）。
    ///
    /// 用本地明文桩数 TCP 连接数：若 ECH 阶段真的起跑，桩一定先收到一条连接
    /// （TLS 握手失败也在计数之后），因此 `hits == 0` 足以证伪「ECH 参选」。
    #[tokio::test]
    async fn direct_success_never_touches_ech() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let port = stub_server("ech", hits.clone());
        let ech = ech_with_ready_channel(port).await;
        let racer = CdnRacer::new(fake_http(Ok("direct".into())), Some(ech), tlds());
        let cands = vec![CdnCandidate::new(
            "doppiocdn.com",
            "https://media-hls.doppiocdn.com/b-hls-1/hls/9/1.m3u8",
        )];
        let win = racer
            .race(&cands, &Vec::new(), |_, res, _| res.is_ok())
            .await
            .expect("直连成功必须胜出");
        assert_eq!(win.response.status, 200);
        assert_eq!(win.tld, "doppiocdn.com");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "直连成功时 ECH 腿不得起跑"
        );
    }

    /// 直连全灭后才走 ECH：ECH 通道拿到可用响应即胜出。
    ///
    /// 单元测试无法自建 TLS 证书，所以直接调阶段 3 并显式给出明文桩的主机/URL
    /// （生产路径的主机名由 `https_host` 过滤后传入，过滤本身另有测试）。
    #[tokio::test]
    async fn ech_fallback_wins_after_all_direct_legs_fail() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let port = stub_server("from-ech", hits.clone());
        let ech = ech_with_ready_channel(port).await;
        let racer = CdnRacer::new(fake_http(Ok("direct".into())), Some(ech.clone()), tlds());
        let targets = vec![(
            "doppiocdn.com".to_string(),
            "media-hls.doppiocdn.com".to_string(),
            "http://media-hls.doppiocdn.com/b-hls-1/hls/9/1.m3u8".to_string(),
        )];
        let mut judged = Vec::new();
        let win = racer
            .ech_fallback(
                &ech,
                &targets,
                &mut |label: &str, res: Result<&HttpResponse, &str>, _ms| {
                    judged.push((label.to_string(), res.is_ok()));
                    res.is_ok()
                },
            )
            .await
            .expect("ECH 通道可用时必须胜出");
        assert_eq!(win.0, "doppiocdn.com");
        assert_eq!(win.1.body, b"from-ech".to_vec());
        assert_eq!(judged.len(), 1, "只有一条候选参与判定");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "ECH 通道应被请求一次"
        );
    }

    /// 直连全灭 + 该主机无 ECH 通道 → 不参选，最终按全灭上报（错误清单来自直连）。
    #[tokio::test]
    async fn ech_fallback_skips_hosts_without_channel() {
        let ech = {
            let base = wreq::Client::builder().build().unwrap();
            crate::ech::EchClients::new(base.clone(), move |_t| Ok(base.clone()))
                .with_hosts(["doppiocdn.com".to_string()])
        };
        ech.seed_unavailable("media-hls.doppiocdn.com").await;
        let racer = CdnRacer::new(fake_http(Err("blocked".into())), Some(ech), tlds());
        let cands = vec![CdnCandidate::new(
            "doppiocdn.com",
            "https://media-hls.doppiocdn.com/b-hls-1/hls/9/1.m3u8",
        )];
        let err = racer
            .race(&cands, &Vec::new(), |_, res, _| res.is_ok())
            .await
            .expect_err("无任何通道时必然全灭");
        match err {
            CdnError::AllFailed { errors, .. } => {
                assert_eq!(errors.len(), 1, "只有直连腿进错误清单: {errors:?}");
            }
            other => panic!("应判全灭，实际: {other}"),
        }
    }

    /// 空 200 必须判不可用——否则会写出空分片（`.media` 边缘的真实行为）。
    #[test]
    fn empty_200_is_not_usable() {
        let empty = Got {
            status: 200,
            content_length: Some(0),
            body: vec![],
            headers: vec![],
        };
        assert!(!empty.usable());
        assert_eq!(empty.describe(), "HTTP 200 (empty body)");

        // 无 Content-Length 但有体 → 可用
        let ok = Got {
            status: 206,
            content_length: None,
            body: vec![1, 2, 3],
            headers: vec![],
        };
        assert!(ok.usable());
        // 404 一律不可用
        let nf = Got {
            status: 404,
            content_length: Some(10),
            body: vec![0; 10],
            headers: vec![],
        };
        assert!(!nf.usable());
        assert_eq!(nf.describe(), "HTTP 404");
    }

    /// 404 仲裁：单腿 404 不够，且任何非 404 应答都推翻"不存在"。
    #[test]
    fn not_found_quorum_needs_two_pure_404s() {
        let mut v = Verdict::new();
        v.failed("doppiocdn.com".into(), Some(404), None);
        assert!(!v.is_not_found(), "单腿 404 不足以判定");

        v.failed("doppiocdn.net".into(), Some(404), None);
        assert!(v.is_not_found(), "两腿纯 404 才判定");

        let mut v2 = Verdict::new();
        v2.failed("a".into(), Some(404), None);
        v2.failed("b".into(), Some(404), None);
        v2.failed("c".into(), Some(403), None);
        assert!(!v2.is_not_found(), "出现非 404 必须推翻");

        let mut v3 = Verdict::new();
        v3.failed("a".into(), Some(404), None);
        v3.failed("b".into(), None, Some("connect timeout".into()));
        assert!(!v3.is_not_found(), "网络错误必须推翻");
    }

    /// 形态感知改写：两种主机语法必须互转，不能朴素 replace。
    #[test]
    fn rewrite_switches_between_grammars() {
        let url = "https://media-hls.doppiocdn.com/b-hls-42/hls/123/seg_1.mp4";
        assert_eq!(
            rewrite_for_tld(url, "doppiocdn.com", "doppiocdn.live"),
            "https://b-hls-42.doppiocdn.live/hls/hls/123/seg_1.mp4"
        );
        assert_eq!(
            rewrite_for_tld(url, "doppiocdn.com", "doppiocdn.net"),
            "https://media-hls.doppiocdn.net/b-hls-42/hls/123/seg_1.mp4"
        );
        // 反向：.live 节点子域 → media-hls.{tld}
        let live = "https://b-hls-42.doppiocdn.live/hls/123/seg_1.mp4";
        assert_eq!(
            rewrite_for_tld(live, "doppiocdn.live", "doppiocdn.org"),
            "https://media-hls.doppiocdn.org/b-hls-42/123/seg_1.mp4"
        );
        // 解析不出形态 → 字符串替换兜底
        assert_eq!(
            rewrite_for_tld(
                "https://x.doppiocdn.com/a.mp4",
                "doppiocdn.com",
                "doppiocdn.net"
            ),
            "https://x.doppiocdn.net/a.mp4"
        );
    }

    /// 节点 ID 必须按路径里的 `b-hls-{node}` 取——首选 TLD 记忆因此按节点生效，
    /// 而不是按主机名（同一节点在不同 TLD 上主机名不同）。
    #[test]
    fn node_id_comes_from_path_segment() {
        assert_eq!(
            extract_node_id(
                "https://media-hls.doppiocdn.net/b-hls-77/hls/x/1.mp4",
                "doppiocdn.net"
            )
            .as_deref(),
            Some("b-hls-77")
        );
        assert_eq!(
            extract_node_id(
                "https://b-hls-77.doppiocdn.live/hls/x/1.mp4",
                "doppiocdn.live"
            )
            .as_deref(),
            Some("b-hls-77")
        );
        // 两种语法给出同一节点键
        assert_eq!(
            extract_node_id(
                "https://media-hls.doppiocdn.org/b-hls-77/x",
                "doppiocdn.org"
            ),
            extract_node_id("https://b-hls-77.doppiocdn.live/hls/x", "doppiocdn.live")
        );
        // 形态不符 → 主机首段
        assert_eq!(
            extract_node_id("https://edge-hls.doppiocdn.com/x", "doppiocdn.com").as_deref(),
            Some("edge-hls")
        );
    }

    /// 候选集合必须排除源 TLD（否则会与阶段 1 的源腿打同一 URL）。
    #[test]
    fn candidates_exclude_source_tld() {
        let url = "https://media-hls.doppiocdn.com/b-hls-1/x.m3u8";
        let c = tld_candidates(url, "doppiocdn.com", &tlds());
        assert_eq!(c.len(), 4);
        assert!(c.iter().all(|(t, _)| t != "doppiocdn.com"));
        assert!(c.iter().all(|(_, u)| u.contains("b-hls-1")));
    }

    /// 首选 TLD 记忆：胜者变化才更新，快照/恢复可跨重启续用。
    #[test]
    fn preferred_tld_memory_roundtrip() {
        let client = wreq::Client::builder().build().unwrap();
        let r = CdnRacer::new(client, None, tlds());
        assert_eq!(r.preferred_tld("b-hls-9"), None);
        r.note_tld_win("b-hls-9", "doppiocdn.live", "doppiocdn.com");
        assert_eq!(
            r.preferred_tld("b-hls-9").as_deref(),
            Some("doppiocdn.live")
        );

        let snap = r.snapshot();
        let r2 = CdnRacer::new(wreq::Client::builder().build().unwrap(), None, tlds());
        r2.restore(snap);
        assert_eq!(
            r2.preferred_tld("b-hls-9").as_deref(),
            Some("doppiocdn.live")
        );
    }

    /// `https_host` 只对 https 域名生效（IP 字面量不参与 ECH）。
    #[test]
    fn https_host_excludes_ip_literals() {
        assert_eq!(
            crate::profile::https_host("https://media-hls.doppiocdn.com/x").as_deref(),
            Some("media-hls.doppiocdn.com")
        );
        assert_eq!(crate::profile::https_host("https://1.2.3.4/x"), None);
        assert_eq!(
            crate::profile::https_host("http://media-hls.doppiocdn.com/x"),
            None
        );
    }
}
