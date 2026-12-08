//! MOUFLON 密钥同步（Cloudflare Worker → 本地密钥表）。
//!
//! 为什么需要这一层：`crates/media` 的内置表只有 4 条 pkey，而 Stripchat 会
//! 不定期换新 pkey。换的那天起，所有走 MOUFLON 的分片文件名都解不开——症状是
//! 「房间在播、分片 404」，看起来像平台挂了，实际是密钥表过期。参考实现
//! （`refs/girlcams/app/internal/live/mouflon.go:138-209`）用一个 Worker 拉
//! `{pkey2pdkey, pkey2keystream, updated_at}` 全量表，**只补本地缺的**。
//!
//! 三条与参考实现逐条对齐的语义：
//!
//! 1. **本地已有的永不覆盖**（`:181-203`）。同步服务推的是全量表，本地可能有
//!    用户手贴的新密钥；覆盖它的表现是「本来能录的台突然解不开」，下一轮又
//!    被冲回来，日志里只看到密钥表反复变。
//! 2. **非法 keystream 忽略而不是整批失败**（`:191-193`）。一条十六进制写错
//!    不该让其余几十条密钥都进不来。
//! 3. **`keys` 是 `pkey2pdkey` 的旧字段名**（`:171-174`）。老 Worker 部署还在
//!    用，读不到新字段时要回退，否则升级客户端后密钥表直接空掉。
//!
//! 与参考实现的差别：**不缓存 `syncedHash` 用于跳过**。参考实现记录
//! `updated_at` 只在变化时更新本地表，但我们的本地表在内存里、进程重启就没了，
//! 按哈希跳过会让重启后的第一次同步什么都不补。宁可每轮都合并（幂等且廉价）。

use std::collections::BTreeMap;

use vigilrec_media::m3u8::{MouflonKeys, BUILTIN_KEYS};
use vigilrec_net::HttpClient;

/// Worker 返回的密钥表。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerKeys {
    /// `pkey2pdkey`（或旧字段名 `keys`）。
    pub pdkeys: BTreeMap<String, String>,
    /// `pkey2keystream`，值为十六进制串，**未校验**（校验在 [`Self::into_keys`]）。
    pub keystreams: BTreeMap<String, String>,
    /// 内容哈希，仅用于日志。
    pub updated_at: Option<String>,
}

impl WorkerKeys {
    /// 是否没有任何可用条目。
    pub fn is_empty(&self) -> bool {
        self.pdkeys.is_empty() && self.keystreams.is_empty()
    }

    /// 转成 [`MouflonKeys`]，顺带丢掉非法 keystream。
    ///
    /// 返回 `(表, 被丢弃的条目数)`——丢弃数要能出现在日志里，否则「Worker 给了
    /// 20 条但只有 3 条生效」这种情况永远查不出来。
    pub fn into_keys(self) -> (MouflonKeys, usize) {
        let mut keys = MouflonKeys::new();
        for (pkey, pdkey) in &self.pdkeys {
            if !pdkey.trim().is_empty() {
                keys.insert_pdkey(pkey.clone(), pdkey.trim().to_string());
            }
        }
        let mut dropped = 0;
        for (pkey, hex) in &self.keystreams {
            if keys.insert_keystream_hex(pkey.clone(), hex).is_err() {
                dropped += 1;
            }
        }
        (keys, dropped)
    }
}

/// 解析 Worker 响应体。
///
/// 字段全部按「缺了就是空」处理：Worker 侧部署版本不一致时少一个字段是常态，
/// 为此让整次同步失败等于自断密钥来源。
pub fn parse_worker_json(text: &str) -> Result<WorkerKeys, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("Worker 响应不是合法 JSON：{e}"))?;
    let obj = v
        .as_object()
        .ok_or_else(|| "Worker 响应不是对象".to_string())?;

    let mut out = WorkerKeys::default();
    // 新字段优先，旧字段名 `keys` 兜底
    for field in ["pkey2pdkey", "keys"] {
        if let Some(map) = obj.get(field).and_then(|m| m.as_object()) {
            for (pkey, val) in map {
                if let Some(s) = val.as_str() {
                    out.pdkeys
                        .entry(pkey.clone())
                        .or_insert_with(|| s.to_string());
                }
            }
        }
    }
    if let Some(map) = obj.get("pkey2keystream").and_then(|m| m.as_object()) {
        for (pkey, val) in map {
            if let Some(s) = val.as_str() {
                out.keystreams
                    .entry(pkey.clone())
                    .or_insert_with(|| s.to_string());
            }
        }
    }
    if let Some(s) = obj.get("updated_at").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            out.updated_at = Some(s.to_string());
        }
    }
    Ok(out)
}

/// 从 Worker 拉一次密钥表。
///
/// `worker_url` 为空时由调用方跳过（见 [`crate::mouflon_sync::should_sync`]），
/// 这里再挡一次是为了让「传空 URL」不至于打出一次指向当前目录的请求。
pub async fn fetch_worker(
    client: &dyn HttpClient,
    worker_url: &str,
    auth_token: &str,
) -> Result<WorkerKeys, String> {
    let url = worker_url.trim();
    if url.is_empty() {
        return Err("mouflon.worker_url 未配置".into());
    }
    let mut headers: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
    let token = auth_token.trim();
    if !token.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
    }
    let resp = HttpClient::get(client, url, &headers)
        .await
        .map_err(|e| format!("Worker 请求失败：{e}"))?;
    if !(200..300).contains(&resp.status) {
        // 401/403 说明 token 不对；这里只报状态码，**不回显 token**
        return Err(format!("Worker 返回状态 {}", resp.status));
    }
    let text = resp
        .text()
        .map_err(|e| format!("Worker 响应不是 UTF-8：{e}"))?;
    parse_worker_json(&text)
}

/// 把 Worker 表合并进本地表，返回新增条目数。
///
/// 内置兜底 4 条**不参与合并**：它们已经在 `MouflonKeys::builtin()` 里，若 Worker
/// 也推了同一条 pkey，`merge_missing` 会因为「本地已有」而跳过——正是要的行为。
pub fn merge_worker(local: &mut MouflonKeys, worker: WorkerKeys) -> MergeReport {
    let updated_at = worker.updated_at.clone();
    let (incoming, dropped) = worker.into_keys();
    let added = local.merge_missing(&incoming);
    MergeReport {
        added,
        dropped,
        total: local.len(),
        updated_at,
    }
}

/// 一次同步的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// 新增条目数（0 表示本地已是最全）。
    pub added: usize,
    /// 因十六进制非法被丢掉的 keystream 条数。
    pub dropped: usize,
    /// 合并后本地表条目数。
    pub total: usize,
    /// Worker 报的内容哈希（仅日志用）。
    pub updated_at: Option<String>,
}

impl MergeReport {
    /// 是否有变化。
    pub fn changed(&self) -> bool {
        self.added > 0
    }
}

/// 初始化本地密钥表：内置 4 条兜底。
pub fn initial_keys() -> MouflonKeys {
    let keys = MouflonKeys::builtin();
    debug_assert_eq!(keys.len(), BUILTIN_KEYS.len());
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_new_field_names() {
        let text = r#"{
            "pkey2pdkey": {"p1": "pd1", "p2": "pd2"},
            "pkey2keystream": {"p2": "00112233445566778899aabbccddeeff"},
            "updated_at": "hash-1"
        }"#;
        let w = parse_worker_json(text).expect("合法");
        assert_eq!(w.pdkeys.len(), 2);
        assert_eq!(w.keystreams.len(), 1);
        assert_eq!(w.updated_at.as_deref(), Some("hash-1"));
        assert!(!w.is_empty());
    }

    /// 老 Worker 部署只有 `keys` 字段（`mouflon.go:171-174`）。
    #[test]
    fn legacy_keys_field_is_accepted() {
        let w = parse_worker_json(r#"{"keys": {"old": "pd"}}"#).expect("合法");
        assert_eq!(w.pdkeys.get("old").map(String::as_str), Some("pd"));
    }

    #[test]
    fn missing_fields_yield_empty_tables() {
        let w = parse_worker_json("{}").expect("空对象合法");
        assert!(w.is_empty());
        assert_eq!(w.updated_at, None);
        // 非对象、非 JSON 都要报错而不是静默成空表——静默会让「密钥没同步上」
        // 表现成「平台又换 pkey 了」
        assert!(parse_worker_json("[]").is_err());
        assert!(parse_worker_json("not json").is_err());
    }

    /// 一条十六进制写错不能让其余密钥进不来（`mouflon.go:191-193`）。
    #[test]
    fn invalid_keystream_is_dropped_not_fatal() {
        let mut local = MouflonKeys::new();
        let w = parse_worker_json(
            r#"{"pkey2keystream": {"good": "00112233445566778899aabbccddeeff", "bad": "zz", "short": "0011"}}"#,
        )
        .expect("合法");
        let report = merge_worker(&mut local, w);
        assert_eq!(report.added, 1, "只有 good 生效");
        assert_eq!(report.dropped, 2, "bad 与 short 都要计数");
        assert!(local.contains("good"));
        assert!(!local.contains("bad"));
    }

    /// 本地手动补的密钥不能被 Worker 冲掉。
    #[test]
    fn local_keys_survive_merge() {
        let mut local = MouflonKeys::new();
        local.insert_pdkey("p1", "manual");
        let w =
            parse_worker_json(r#"{"pkey2pdkey": {"p1": "remote", "p2": "pd2"}}"#).expect("合法");
        let report = merge_worker(&mut local, w);
        assert_eq!(report.added, 1);
        assert_eq!(
            local.key_stream("p1"),
            Some(vigilrec_media::m3u8::sha256(b"manual"))
        );
        assert!(local.contains("p2"));
    }

    #[test]
    fn initial_keys_are_the_builtin_four() {
        let keys = initial_keys();
        assert_eq!(keys.len(), 4);
        for (pkey, _) in BUILTIN_KEYS {
            assert!(keys.contains(pkey), "缺内置 pkey {pkey}");
        }
    }

    #[test]
    fn empty_url_is_rejected_before_any_request() {
        // 用 `PlainClient` 会真的发请求；这里只验「空 URL 不进入请求路径」
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let client = vigilrec_net::PlainClient::new();
        let err = rt
            .block_on(fetch_worker(client.as_ref(), "   ", "tok"))
            .expect_err("空 URL 必须报错");
        assert!(err.contains("worker_url"), "{err}");
    }
}
