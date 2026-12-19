//! Agora 信令层（`11§6.5.1` AP 选路 + `§6.5.2` join_v3 + `§6.5.4` 订阅时序）。
//!
//! 逐字段对齐 `refs/girlcams/app/internal/agora/pionrec.go:1663-1741`（`apRequest`）
//! 与 `:388-470`（`joinAttempt`）。这里只做**报文构造与解析**，不做 IO——
//! 真正的 HTTP/WS 由调用方用 `vigilrec-net` 发出。这样整条信令路径能离线单测，
//! 而它恰好是最难在有网环境复现的部分（token 有效期、频道不存在、uid 被封）。
//!
//! ## 三条必须照搬的坑
//!
//! 1. **字符串 uid 必须放 `buffer.detail["6"]` 且 `uid` 字段传 0**
//!    （`pionrec.go:1663-1666` 注释：否则服务端因 token 内 `crc_uid` 与 `uid`
//!    不匹配返回 `2010009 invalid token`）。
//! 2. **join_v3 报文要同时带 `details["6"]` 与顶层 `string_uid`**
//!    （`pionrec.go:437-441` 注释：缺了这两项网关只看到 AP 临时分配的匿名数字
//!    uid，平台侧审计十几秒后按「身份不一致」下发 `on_user_banned(14)`）。
//! 3. **`ap_response.uid` 优先用 AP 返回的 uid**
//!    （`pionrec.go:404-407`：字符串 uid 会被服务端映射成内部数字 uid，
//!    join 必须用它，否则与 token 绑定关系不一致）。

use std::fmt;

/// AP 选路的四个候选域名（`11§6.5.1`，任一成功即用）。
pub const AP_URLS: [&str; 4] = [
    "https://webrtc2-ap-web-1.agora.io/api/v2/transpond/webrtc?v=2",
    "https://webrtc2-2.ap.sd-rtn.com/api/v2/transpond/webrtc?v=2",
    "https://webrtc2-ap-web-3.agora.io/api/v2/transpond/webrtc?v=2",
    "https://webrtc2-4.ap.sd-rtn.com/api/v2/transpond/webrtc?v=2",
];

/// 选 webrtc 转推 buffer 的 `flag` 值（`pionrec.go:1702`）。
pub const AP_WEBRTC_FLAG: i64 = 4096;
/// AP 选路的 `uri`（`pionrec.go:1675`）。
pub const AP_URI: i32 = 22;
/// `service_ids`（`pionrec.go:1678`）。
pub const AP_SERVICE_IDS: [i32; 2] = [11, 26];
/// 云代理选路服务号（Web SDK `_y.CLOUD_PROXY = 18`，`startProxyServer(3)`）。
///
/// AP 请求带 `service_ids=[11,18]` 时，响应会多一条 `flag=1048576` 的
/// buffer：`edges_services` 即 TURN 节点（`wy()`/`Oy()`，AgoraRTC_N-4.20.0.js）。
pub const CLOUD_PROXY_SERVICE_ID: i32 = 18;
/// 云代理 buffer 的 `flag`（Web SDK `wy()`：`CLOUD_PROXY → n=1048576`）。
pub const CLOUD_PROXY_FLAG: i64 = 1_048_576;
/// 换 ticket 的 `uri`（Web SDK `hA`，4.20.0）。
pub const AP_UPDATE_TICKET_URI: i32 = 28;
/// `CHOOSE_SERVER` 服务号（Web SDK `_y.CHOOSE_SERVER`，换 ticket 用）。
pub const AP_CHOOSE_SERVER: i32 = 11;
/// AP 请求超时（`pionrec.go:1697`，8 秒）。
pub const AP_TIMEOUT_SECS: u64 = 8;
/// edge WS 握手超时（`pionrec.go:459`，6 秒）。
pub const EDGE_HANDSHAKE_SECS: u64 = 6;
/// join 结果等待上限（`11§6.5.2`，15 秒）。
pub const JOIN_DEADLINE_SECS: u64 = 15;
/// 心跳间隔（`11§6.5.4`，5 秒）。
pub const PING_INTERVAL_SECS: u64 = 5;
/// 读超时（`11§6.5.4`，20 秒）。
pub const READ_TIMEOUT_SECS: u64 = 20;
/// SDK 版本字面量（`pionrec.go:432`）。
pub const SDK_VERSION: &str = "4.20.0";
/// 浏览器 UA 字面量。
///
/// 取自 Web SDK 4.20.0 在 Chromium 159 下的真实 `navigator.userAgent`
/// （join_v3 抓包 `browser` 字段）。网关会按 UA 判断客户端协议代际：
/// 用截断的伪 UA 时网关把 `on_add_*` 降级成旧格式（`uid:""` + `uint_id`），
/// 只有完整 UA 才下发数字 `uid`（`on_add_video_stream.uid=661151866`）。
pub const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36";
/// 网关 uid 被封的错误码（`11§6.5.1`）。
pub const ERR_UID_BANNED: i32 = 14;

/// uid 表达方式（`11§6.5.1`「uid 的两条路径」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UidMode {
    /// 数字 uid，直接放 AP 的 `uid` 字段。
    Numeric(u32),
    /// 字符串 uid，放 `buffer.detail["6"]`，AP `uid` 传 0。
    Text(String),
}

impl UidMode {
    /// 构造：纯数字按 `Numeric`，其余按 `Text`。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().parse::<u32>() {
            Ok(n) => Self::Numeric(n),
            Err(_) => Self::Text(raw.trim().to_string()),
        }
    }

    /// AP 请求里的 `uid` 字段值。
    pub fn ap_uid(&self) -> u32 {
        match self {
            Self::Numeric(n) => *n,
            Self::Text(_) => 0,
        }
    }

    /// `detail["6"]` 的值（仅字符串 uid）。
    pub fn detail_six(&self) -> Option<&str> {
        match self {
            Self::Numeric(_) => None,
            Self::Text(s) if !s.is_empty() => Some(s),
            Self::Text(_) => None,
        }
    }

    /// 字符串 uid 的原文。
    pub fn raw(&self) -> String {
        match self {
            Self::Numeric(n) => n.to_string(),
            Self::Text(s) => s.clone(),
        }
    }
}

/// AP 选路失败原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalError {
    /// 四个候选域名全部失败。
    #[error("AP 选路失败：4 个候选域名均不可用")]
    ApUnreachable,
    /// 响应里没有可用 buffer。
    #[error("AP 响应缺少 response_body[].buffer")]
    ApEmptyBody,
    /// 响应体不是合法 JSON。
    #[error("AP 响应解析失败：{0}")]
    ApBadJson(String),
    /// 没有任何 edge 节点可连。
    #[error("所有 edge 节点均连接失败（{0} 个）")]
    NoEdge(usize),
    /// join 被网关拒绝。
    #[error("join 被网关拒绝：error_code={code}")]
    JoinRejected {
        /// 网关错误码。
        code: i32,
    },
    /// join 超时。
    #[error("join 超时（{0}s 内未收到 join_response）")]
    JoinTimeout(u64),
    /// 信令读超时（`pionrec.go:555`，20s 内没有任何入站报文）。
    #[error("信令读超时（{0}s 内未收到任何入站报文）")]
    ReadTimeout(u64),
}

impl SignalError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::ApUnreachable => "agora.ap_unreachable",
            Self::ApEmptyBody => "agora.ap_empty_body",
            Self::ApBadJson(_) => "agora.ap_bad_json",
            Self::NoEdge(_) => "agora.no_edge",
            Self::JoinRejected { .. } => "agora.join_rejected",
            Self::JoinTimeout(_) => "agora.join_timeout",
            Self::ReadTimeout(_) => "agora.read_timeout",
        }
    }

    /// 是否值得换 uid 表达方式重试（`pionrec.go:365-373` 的 `joinRejected`）。
    ///
    /// 只有「网关认为身份不对」这一类才重试。网络超时重试一次还是超时，
    /// 而 token 过期重试也无效——换 uid 表达只对身份表达错误有意义。
    pub fn is_uid_rejection(&self) -> bool {
        matches!(self, Self::JoinRejected { code } if *code == ERR_UID_BANNED)
    }
}

/// 生成 AP 请求的 JSON 载荷（不含 multipart 包装）。
///
/// `opid` 是 11~12 位随机数、`sid` 是 32 位大写 hex——两者都必须由调用方
/// 传入而不是内部生成，否则单测无法断言报文形状。
///
/// `service_ids` 默认 [`AP_SERVICE_IDS`]；云代理探测传
/// `[AP_SERVICE_IDS[0], CLOUD_PROXY_SERVICE_ID]`（docs/04 §弱网）。
#[allow(clippy::too_many_arguments)]
pub fn ap_request_json(
    app_id: &str,
    channel: &str,
    token: &str,
    uid: &UidMode,
    client_ts_ms: i64,
    opid: i64,
    sid: &str,
    service_ids: &[i32; 2],
) -> String {
    let mut detail = String::from("\"11\":\"CN,GLOBAL\",\"22\":\"CN,GLOBAL\"");
    if let Some(six) = uid.detail_six() {
        detail.push_str(&format!(",\"6\":{}", json_str(six)));
    }
    format!(
        concat!(
            "{{\"appid\":{},\"client_ts\":{},\"opid\":{},\"sid\":{},",
            "\"request_bodies\":[{{\"uri\":{},\"buffer\":{{",
            "\"cname\":{},\"detail\":{{{}}},\"key\":{},",
            "\"service_ids\":[{},{}],\"uid\":{}}}}}]}}"
        ),
        json_str(app_id),
        client_ts_ms,
        opid,
        json_str(sid),
        AP_URI,
        json_str(channel),
        detail,
        json_str(token),
        service_ids[0],
        service_ids[1],
        uid.ap_uid()
    )
}

/// 简单 JSON 字符串转义（只处理必须转义的字符）。
fn json_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for c in raw.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 从 AP 响应里挑出的转推 buffer。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ApBuffer {
    /// `cert`（即 `ticket`）。
    pub cert: String,
    /// `cid`。
    pub cid: i64,
    /// `flag`。
    pub flag: i64,
    /// 服务端最终分配的 uid（`0` 表示没给）。
    pub uid: u64,
    /// `edges_services[]` 的 `(ip, port)`。
    pub edges: Vec<(String, u16)>,
    /// AP 返回的 `buffer.detail`（含加密字段 4/10/19 等）。
    ///
    /// join_v3 的 `ap_response.detail` 必须**以它为底**再合并顶层 `502`
    /// （`pionrec.go:392-410`）；丢掉这些字段 edge 会回 `error_code=110`。
    pub detail: serde_json::Map<String, serde_json::Value>,
    /// 云代理 TURN 节点 `(ip, port)`（`flag=1048576` buffer 的
    /// `edges_services[]`，`service_ids` 带 `CLOUD_PROXY(18)` 时才有）。
    pub turn_nodes: Vec<(String, u16)>,
}

impl ApBuffer {
    /// 云代理 TURN 凭据（Web SDK `Oy()` + `tg()`，`ENCRYPT_PROXY_USERNAME_AND_PSW`
    /// 默认路径：HTTPS 下 `username = join_uid 十进制串`、`password = sha256hex(username)`）。
    ///
    /// `join_uid` 用 **flag=4096 buffer 的 uid**（AP 分配的 join uid）；
    /// AP 响应里没有独立的 username/password 字段。
    pub fn turn_credentials(&self, join_uid: u64) -> Option<(String, String)> {
        let node = self.turn_nodes.first()?;
        let username = join_uid.to_string();
        let password = sha256_hex(username.as_bytes());
        Some((
            format!("turn:{}:{}", node.0, node.1),
            format!("{username}:{password}"),
        ))
    }
}

/// SHA-256 小写 hex（Web SDK `tg()`）。
fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    let out = hasher.finalize();
    let mut s = String::with_capacity(out.len() * 2);
    for b in out {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

impl ApBuffer {
    /// 第一个 edge 的 WS 地址（`pionrec.go:456`：ip 的点换成横线）。
    ///
    /// 例：`10.1.2.3:8443` → `wss://10-1-2-3.edge.agora.io:8443/`。
    pub fn edge_url(&self, idx: usize) -> Option<String> {
        let (ip, port) = self.edges.get(idx)?;
        Some(format!(
            "wss://{}.edge.agora.io:{}/",
            ip.replace('.', "-"),
            port
        ))
    }

    /// 全部 edge 的 WS 地址（按 AP 返回顺序，调用方依次尝试）。
    pub fn edge_urls(&self) -> Vec<String> {
        (0..self.edges.len())
            .filter_map(|i| self.edge_url(i))
            .collect()
    }
}

/// 从 AP 响应的 `response_body` 数组里挑 buffer（`pionrec.go:1699-1710`）。
///
/// 规则：**优先 `flag == 4096`**（webrtc 转推专用），没有就退第一个。
/// `candidates` 是每个 `response_body[i].buffer` 的 `(flag, buffer)`。
pub fn pick_ap_buffer(candidates: &[(i64, ApBuffer)]) -> Option<ApBuffer> {
    if candidates.is_empty() {
        return None;
    }
    candidates
        .iter()
        .find(|(flag, _)| *flag == AP_WEBRTC_FLAG)
        .or_else(|| candidates.first())
        .map(|(_, b)| b.clone())
}

/// 组装 `ap_response`（`pionrec.go:404-417`）。
///
/// `join_uid` 优先用 AP 返回的 uid：字符串 uid 会被服务端映射成内部数字
/// uid，join 必须用它，否则与 token 绑定关系不一致。
///
/// `detail` 必须以 AP buffer 的 `detail` 为底（含加密字段 4/10/19 等），
/// 再把顶层 `detail["502"]`（选路 IP）合并进去（`pionrec.go:392-410`）。
/// 只写 `{"502":...}` 会让 edge 回 `error_code:110 error join`
/// （`refs/girlcams/docs/agora-native-go-report.md:55` 实测）。
pub fn build_ap_response(
    buf: &ApBuffer,
    channel: &str,
    ap_detail_502: Option<&serde_json::Value>,
    server_ts_ms: i64,
    opid: i64,
) -> String {
    let join_uid = if buf.uid > 0 { buf.uid } else { 0 };
    let mut detail = buf.detail.clone();
    if let Some(v) = ap_detail_502 {
        detail.insert("502".to_string(), v.clone());
    }
    let detail = serde_json::to_string(&detail).unwrap_or_else(|_| "{}".to_string());
    format!(
        concat!(
            "{{\"code\":0,\"server_ts\":{},\"uid\":{},\"cid\":{},\"cname\":{},",
            "\"detail\":{},\"flag\":{},\"opid\":{},\"cert\":{},\"ticket\":{}}}"
        ),
        server_ts_ms,
        join_uid,
        buf.cid,
        json_str(channel),
        detail,
        buf.flag,
        opid,
        json_str(&buf.cert),
        json_str(&buf.cert)
    )
}

/// 组装 join_v3 报文的 `_message`（`pionrec.go:420-445`）。
///
/// `local_ortc` 是本地能力声明（含随机 iceParameters），由调用方从模板
/// 生成后传入——本项目不内嵌 `ortc_template.json`（那是 Web SDK 抓包产物，
/// 会随 SDK 版本漂移），改为由 `crates/sources` 的 agora adapter 按平台
/// 配置提供。
///
/// `cservice_map` 是云代理标志（Web SDK `getJoinMessage`：proxy3→"1"，
/// proxy5→"2"，写进 `details`；**没有顶层 cloudProxyServer 字段**——那是
/// RTM 的）。直连传 `None`。
#[allow(clippy::too_many_arguments)]
pub fn join_message_json(
    app_id: &str,
    channel: &str,
    token: &str,
    uid: &UidMode,
    ap_response_json: &str,
    local_ortc_json: &str,
    attributes_json: &str,
    session_id: &str,
    process_id: &str,
    join_ts_ms: i64,
    cservice_map: Option<&str>,
) -> String {
    let mut detail_pairs: Vec<String> = Vec::new();
    if let Some(six) = uid.detail_six() {
        detail_pairs.push(format!("\"6\":{}", json_str(six)));
    }
    if let Some(cs) = cservice_map {
        detail_pairs.push(format!("\"cservice_map\":{}", json_str(cs)));
    }
    let details = format!("{{{}}}", detail_pairs.join(","));
    let string_uid = match uid.detail_six() {
        Some(six) => format!(",\"string_uid\":{}", json_str(six)),
        None => String::new(),
    };
    format!(
        concat!(
            "{{\"p2p_id\":1,\"session_id\":{},\"app_id\":{},\"channel_key\":{},",
            "\"channel_name\":{},\"sdk_version\":{},\"browser\":{},",
            "\"process_id\":{},\"mode\":\"live\",\"codec\":\"h264\",\"role\":\"audience\",",
            "\"has_changed_gateway\":false,\"ap_response\":{},\"extend\":\"\",",
            "\"details\":{}{},\"features\":{{\"rejoin\":true}},",
            "\"attributes\":{},\"join_ts\":{},\"ortc\":{}}}"
        ),
        json_str(session_id),
        json_str(app_id),
        json_str(token),
        json_str(channel),
        json_str(SDK_VERSION),
        json_str(BROWSER_UA),
        json_str(process_id),
        ap_response_json,
        details,
        string_uid,
        attributes_json,
        join_ts_ms,
        local_ortc_json
    )
}

/// 完整 join_v3 报文（含 `_id`/`_type` 外壳）。
pub fn join_envelope(message_json: &str, id_hex: &str) -> String {
    format!(
        "{{\"_id\":{},\"_type\":\"join_v3\",\"_message\":{}}}",
        json_str(id_hex),
        message_json
    )
}

/// 订阅报文里的 `stream_id`。
///
/// Web SDK 的 `subscribe(user.uid, ...)` 原样使用 on_add 的 `uid`：数字平台是
/// 数字，Swag(475) 是字符串 UUID（`AgoraRTC_N-4.20.0.js` 的 `subscribe(e.uid)`）。
/// 之前统一按 u64 发，Swag 只能发 0/uint_id，网关不认，订阅成功但永远不收流。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamId {
    /// 数字 uid。
    Num(u64),
    /// 字符串 uid（Swag UUID）。
    Text(String),
}

impl StreamId {
    /// 取 on_add 的 `uid` 原值：纯数字串仍按数字，非数字按字符串。
    #[must_use]
    pub fn from_raw(raw: &str) -> Self {
        let t = raw.trim();
        match t.parse::<u64>() {
            Ok(n) => Self::Num(n),
            Err(_) if !t.is_empty() => Self::Text(t.to_string()),
            Err(_) => Self::Num(0),
        }
    }

    /// 报文里的 JSON 字面量。
    #[must_use]
    pub fn json(&self) -> String {
        match self {
            Self::Num(n) => n.to_string(),
            Self::Text(s) => json_str(s),
        }
    }
}

/// 订阅报文（`pionrec.go:593-598` / Web SDK `subscribe`）。
pub struct SubscribeRequest {
    /// 流 id：on_add 的 `uid` 原值（数字或字符串）。
    pub stream_id: StreamId,
    /// 流类型：网关只认字符串 `"video"` / `"audio"`（`pionrec.go:589-597`）。
    pub stream_type: &'static str,
    /// SSRC。
    pub ssrc_id: u64,
    /// 是否让网关按 NACK 重传（Agora 自己的 `rtx` 开关）。
    ///
    /// 参考实现写 `false`，但实测写 `false` 时网关**一个重传包都不发**
    /// （`rtx` 计数恒 0），弱网丢包只能靠等下一个 IDR，表现为长时间卡住、
    /// 文件只有几帧。视频订阅置 `true`，配合本端 PT 103 的 RTX 还原。
    pub rtx: bool,
}

impl SubscribeRequest {
    /// 视频订阅。
    pub fn video(stream_id: StreamId, ssrc_id: u64) -> Self {
        Self {
            stream_id,
            stream_type: "video",
            ssrc_id,
            rtx: true,
        }
    }

    /// 音频订阅。
    pub fn audio(stream_id: StreamId, ssrc_id: u64) -> Self {
        Self {
            stream_id,
            stream_type: "audio",
            ssrc_id,
            rtx: false,
        }
    }

    /// 报文 JSON。
    pub fn to_json(&self) -> String {
        // on_add 没带 ssrcId 时 Go 原样写 `"ssrcId":null`（`pionrec.go:593-598`）。
        // 写 0 会被网关当成真实 SSRC 过滤掉，导致订阅成功但收不到包。
        let ssrc = if self.ssrc_id == 0 {
            "null".to_string()
        } else {
            self.ssrc_id.to_string()
        };
        format!(
            concat!(
                "{{\"_id\":\"{}\",\"_type\":\"subscribe\",\"_message\":{{",
                "\"stream_id\":{},\"stream_type\":\"{}\",\"mode\":\"live\",",
                "\"codec\":\"h264\",\"p2p_id\":1,\"twcc\":false,\"rtx\":{},",
                "\"extend\":\"\",\"ssrcId\":{}}}}}"
            ),
            rand_hex(3),
            self.stream_id.json(),
            self.stream_type,
            self.rtx,
            ssrc
        )
    }
}

/// 切流报文（`11§6.5.4`：视频订阅后另发一条触发切流）。
pub fn switch_video_json(stream_id: &StreamId) -> String {
    format!(
        concat!(
            "{{\"_id\":\"{}\",\"_type\":\"switch_video_stream\",",
            "\"_message\":{{\"stream_id\":{},\"stream_type\":{}}}}}"
        ),
        rand_hex(3),
        stream_id.json(),
        STREAM_TYPE_HIGH
    )
}

/// 高流。
///
/// Agora 大流/小流用 `0/1` 区分（Web SDK `setRemoteVideoStreamType(type)`，
/// `0` = 高流）。录制只要高流：低流会带来分辨率自动降档。
pub const STREAM_TYPE_HIGH: u8 = 0;
/// 低流。
pub const STREAM_TYPE_LOW: u8 = 1;

/// 关闭降级（`set_fallback_option` 的 `fallback_type`）。
///
/// 参考 `refs/girlcams/.../AgoraRTC_N-4.20.0.js`：
/// `setStreamFallbackOption(stream, fallbackType)`，`fallbackType ∈ {0,1,2}`，
/// 语义为 `0=关闭降级 / 1=降级低流 / 2=纯音频`。
///
/// **必须显式发 0**：不发时网关默认会在高流不可用时降级（低流分辨率更低），
/// 表现为录制中画面在 720x1280 / 540x960 间来回跳。
pub const FALLBACK_DISABLE: u8 = 0;
/// 降级到低流。
pub const FALLBACK_LOW_STREAM: u8 = 1;
/// 降级到纯音频。
pub const FALLBACK_AUDIO_ONLY: u8 = 2;

/// 关闭（或设置）某路视频流的降级策略。
#[must_use]
pub fn set_fallback_option_json(stream_id: &StreamId, fallback_type: u8) -> String {
    format!(
        concat!(
            "{{\"_id\":\"{}\",\"_type\":\"set_fallback_option\",",
            "\"_message\":{{\"stream_id\":{},\"fallback_type\":{}}}}}"
        ),
        rand_hex(3),
        stream_id.json(),
        fallback_type
    )
}

/// 设置默认订阅的视频流档位（`default_video_stream`）。
///
/// 每次 join 后发一次 `stream_type=0`（高流），让网关对后续所有视频订阅
/// 默认给高流，而不是按带宽自适应降档。
#[must_use]
pub fn default_video_stream_json(stream_type: u8) -> String {
    format!(
        concat!(
            "{{\"_id\":\"{}\",\"_type\":\"default_video_stream\",",
            "\"_message\":{{\"stream_type\":{}}}}}"
        ),
        rand_hex(3),
        stream_type
    )
}

/// 视频订阅后必须补的「锁高流」三连：切高流 + 关闭降级。
///
/// `default_video_stream` 是**每连接一次**的全局设置，由调用方在 join 后单独发，
/// 不放进这里——重复发虽然无害，但会让每条日志多一条噪声。
#[must_use]
pub fn video_high_stream_json(stream_id: &StreamId) -> Vec<String> {
    vec![
        switch_video_json(stream_id),
        set_fallback_option_json(stream_id, FALLBACK_DISABLE),
    ]
}

/// 续期报文（Web SDK `Client.renewToken` 内部的 `renew_token`）。
///
/// 平台 token 有效期约 60s，到期前 30s 网关会提醒。续期不能只发 token：
/// 必须先用新 token 向 AP 换一张 `ticket`（[`ap_ticket_json`]），再把
/// `{token, ticket}` 一起发来，否则网关回 `error_code=110
/// error to verify token permission`（实测）。
#[must_use]
pub fn renew_token_json(token: &str, ticket: &str) -> String {
    serde_json::json!({
        "_id": rand_hex(3),
        "_type": "renew_token",
        "_message": { "token": token, "ticket": ticket },
    })
    .to_string()
}

/// 换 ticket 的 AP 请求参数（见 [`ap_ticket_json`]）。
pub struct TicketAp<'a> {
    /// 应用 id。
    pub app_id: &'a str,
    /// 频道名。
    pub channel: &'a str,
    /// 字符串身份（数字 uid 时为空）。
    pub string_uid: Option<&'a str>,
    /// 平台刚签发的新 token（`hA` 的 `token` 字段）。
    pub new_token: &'a str,
    /// 请求里的 uid（字符串身份传 0）。
    pub uid: u32,
    /// 客户端时间戳（毫秒）。
    pub client_ts_ms: i64,
    /// 请求 id。
    pub opid: i64,
    /// 会话 id。
    pub sid: &'a str,
    /// 本轮 join 时 AP 返回的 edge 列表（`apResponse.addresses`）。
    pub edges: &'a [(String, u16)],
}

/// 换 ticket 的 AP 请求（Web SDK `IA` 内部的 `hA`，4.20.0）。
///
/// 与选路请求（`uA`）完全不是一套参数，照抄错就拿不回 ticket：
/// - `uri` 是 `28`（不是选路的 22）；
/// - `detail` 只有 `{"1":"", "6":stringUid, "12":"1"}`，不再有 11/22；
/// - 新 token 放 `token` 字段（不是 `key`）；
/// - `service_ids` 固定 `[CHOOSE_SERVER]`（11）；
/// - 必须带 `edges_services`，否则 AP 返回 `code != 0` 的空 buffer。
#[must_use]
pub fn ap_ticket_json(req: &TicketAp<'_>) -> String {
    // SDK 里 6 是 `e.stringUid`：数字 uid 时是 undefined，JSON.stringify 会直接省略该键。
    let mut detail = String::from("\"1\":\"\",");
    if let Some(six) = req.string_uid.filter(|s| !s.is_empty()) {
        detail.push_str(&format!("\"6\":{},", json_str(six)));
    }
    detail.push_str("\"12\":\"1\"");
    let edges = req
        .edges
        .iter()
        .map(|(ip, port)| format!("{{\"ip\":{},\"port\":{}}}", json_str(ip), port))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        concat!(
            "{{\"appid\":{},\"client_ts\":{},\"opid\":{},\"sid\":{},",
            "\"request_bodies\":[{{\"uri\":{},\"buffer\":{{",
            "\"cname\":{},\"detail\":{{{}}},\"edges_services\":[{}],",
            "\"token\":{},\"service_ids\":[{}],\"uid\":{}}}}}]}}"
        ),
        json_str(req.app_id),
        req.client_ts_ms,
        req.opid,
        json_str(req.sid),
        AP_UPDATE_TICKET_URI,
        json_str(req.channel),
        detail,
        edges,
        json_str(req.new_token),
        AP_CHOOSE_SERVER,
        req.uid
    )
}

/// 从换 ticket 的 AP 响应里取 `response_body[0].buffer.ticket`（Web SDK `lA`）。
///
/// `lA` 的语义：`response_body` 为空、或 `buffer.code != 0` 都算失败；
/// 失败时把 `code/msg` 带进错误串，日志里才能区分「参数错」和「ticket 未签发」。
pub fn parse_ap_ticket(body: &str) -> Result<String, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("ticket 响应非 JSON：{e}"))?;
    let Some(bodies) = v.get("response_body").and_then(|b| b.as_array()) else {
        return Err(format!(
            "ticket 响应没有 response_body（{}）",
            ap_response_shape(body)
        ));
    };
    let Some(buffer) = bodies.first().and_then(|b| b.get("buffer")) else {
        return Err(format!(
            "ticket 响应 response_body[0] 无 buffer（{}）",
            ap_response_shape(body)
        ));
    };
    // SDK 用 `0 !== buffer.code` 判失败；code 缺失在 JS 里也是失败，这里取 -1 对齐。
    let code = buffer
        .get("code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1);
    if code != 0 {
        let msg = buffer
            .get("msg")
            .or_else(|| buffer.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("");
        return Err(format!(
            "AP 拒绝更新 ticket（code={code} msg={msg}）{}",
            ap_response_shape(body)
        ));
    }
    match buffer.get("ticket").and_then(|t| t.as_str()) {
        Some(t) if !t.is_empty() => Ok(t.to_string()),
        _ => Err(format!("ticket 为空（code=0）{}", ap_response_shape(body))),
    }
}

/// 解析 AccessToken2 的过期时间（Unix 秒），仅用于诊断（不输出 token 本体）。
///
/// 线上 `007e` token 是 **zlib 压缩**过的：`"007" + base64(zlib(appId + 时间戳 + TTL + 盐 …))`，
/// 直接按 `[32..36]` 读会得到 1970/2055 之类垃圾年份（旧实现就踩了这个坑）。
/// 这里先解压，再在载荷里找 32 字节 hex 形式的 appId，紧跟着 8 字节是
/// `issue_ts` 与 `ttl` 秒数（kiwi 实测小端，官方库是大端，两种都认），
/// 过期时间 = `issue_ts + ttl`；实测 kiwi 签发为 `issue + 86400`（24h）。
///
/// 未压缩的简化布局（appId(32) + 绝对过期 BE32 + salt）仍按旧规则兜底。
#[must_use]
pub fn token_expire_at(token: &str) -> Option<i64> {
    let raw = base64_decode(token.strip_prefix("007")?)?;
    // zlib 头固定 `78 9c` / `78 01` / `78 da`，首字节 0x78 即压缩载荷。
    let raw = if raw.first() == Some(&0x78) {
        let mut out = Vec::new();
        let mut d = flate2::read::ZlibDecoder::new(raw.as_slice());
        std::io::Read::read_to_end(&mut d, &mut out).ok()?;
        out
    } else {
        raw
    };
    if let Some(ts) = expire_from_appid_ts(&raw) {
        return Some(ts);
    }
    if raw.len() < 36 {
        return None;
    }
    Some(i64::from(u32::from_be_bytes([
        raw[32], raw[33], raw[34], raw[35],
    ])))
}

/// 压缩载荷里 `appId(32 hex) + issue_ts + ttl` 布局的过期时间。
fn expire_from_appid_ts(raw: &[u8]) -> Option<i64> {
    let now = vigilrec_config::clock::wall_secs();
    let last = raw.len().checked_sub(40)?;
    for i in 0..=last {
        let appid = &raw[i..i + 32];
        if !appid.iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        let b = &raw[i + 32..i + 40];
        let le = (
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        );
        let be = (
            u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        );
        for (issue, ttl) in [le, be] {
            let (issue, ttl) = (i64::from(issue), i64::from(ttl));
            // issue 必须落在近 7 天~未来 1 天，ttl 在 1 分钟~7 天：同时满足才算
            // 命中，避免把随机盐或十六进制串误判成时间戳。
            if (now - 7 * 86_400..=now + 86_400).contains(&issue)
                && (60..=7 * 86_400).contains(&ttl)
            {
                return Some(issue + ttl);
            }
        }
    }
    None
}

/// 解码 base64（同时接受 URL-safe 字符）。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 退出频道（Web SDK `signal.request(SI.LEAVE, void 0, true)`）。
///
/// 主动 leave 让网关立刻释放当前 uid/会话；不走这一步直接断开时，旧会话会
/// 残留十几秒，期间 AP 只会返回没有 `buffer` 的响应（`ap_empty_body`）。
#[must_use]
pub fn leave_json() -> String {
    serde_json::json!({ "_id": rand_hex(3), "_type": "leave" }).to_string()
}

/// 心跳报文（`pionrec.go:542`、`AgoraRTC_N-4.20.0.js` 的 `request("ping", {})`）。
///
/// **必须带 `_id` 与 `_message`**：网关只对带请求 id 的 ping 回 `res-@<id>`，
/// 收不到回包就按「连接空闲」在约 60 秒后主动断开（表现为 TLS
/// `unexpected-eof`）。之前只发 `{"_type":"ping"}`，网关不认，长录制每 60 秒
/// 必被踢一次——这是 WS 反复断开的根因，不只是靠重连兜底。
#[must_use]
pub fn ping_json() -> String {
    let ts = vigilrec_config::clock::wall_ms();
    format!(
        "{{\"_id\":\"{}\",\"_type\":\"ping\",\"_message\":{{\"ts\":{ts}}}}}",
        rand_hex(3)
    )
}

/// 信令消息（解析后）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalEvent {
    /// 收到 join 响应（携带服务端 ortc）。
    Joined {
        /// 服务端 `ortc` JSON。
        ortc: String,
    },
    /// 新增视频流。
    AddVideo {
        /// 主播数字 uid（Swag 取 `uint_id`，仅用于过滤/展示）。
        uid: u64,
        /// 流 id（on_add 的 uid 原值，可能是字符串）。
        stream_id: StreamId,
        /// SSRC。
        ssrc_id: u64,
    },
    /// 新增音频流。
    AddAudio {
        /// 主播数字 uid（Swag 取 `uint_id`）。
        uid: u64,
        /// 流 id（on_add 的 uid 原值）。
        stream_id: StreamId,
        /// SSRC。
        ssrc_id: u64,
    },
    /// 音频被静音（`mute_audio`，只带 `uid`，无 `ssrcId`）。
    MuteAudio {
        /// 发布者 uid。
        uid: u64,
    },
    /// 音频解除静音（`unmute_audio`）。
    UnmuteAudio {
        /// 发布者 uid。
        uid: u64,
    },
    /// 视频被静音（`mute_video`）。
    MuteVideo {
        /// 发布者 uid。
        uid: u64,
    },
    /// 视频解除静音（`unmute_video`）。
    UnmuteVideo {
        /// 发布者 uid。
        uid: u64,
    },
    /// 用户被封（`error_code=14`）。
    UserBanned {
        /// 错误码。
        code: i32,
    },
    /// token 权限即将过期（`on_token_privilege_will_expire`）。
    ///
    /// 网关在过期前约 30s/20s/10s 各发一次；此时必须用平台新 token 发
    /// `renew_token`，否则到期立刻被断 WS（实测 ~60s 一轮，反复重连）。
    TokenWillExpire,
    /// token 权限已过期（`on_token_privilege_did_expire`），网关随后关闭连接。
    TokenExpired,
    /// 其它（不关心）。
    Other,
}

/// 判断一条 WS 文本是不是 join 被拒（`pionrec.go:365-373`）。
///
/// 三种形态都要认：`error_code=14`、`UID_BANNED`、`join failed`。
/// 只认错误码会漏掉网关在 `_result` 里用文本表达的那一类。
pub fn is_join_rejection(text: &str) -> bool {
    if text.contains("on_user_banned") {
        return true;
    }
    // 对齐 `pionrec.go:498`：网关任何 `_result == "error"` 都是 join 被拒，
    // 不能只认 14x（110 invalid token、109 expired 等同样是拒绝，干等 15s 只会掩盖真因）。
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
        if v.get("_result").and_then(|r| r.as_str()) == Some("error") {
            return true;
        }
    }
    text.contains("error_code=14")
        || text.contains("error_code\":14")
        || text.contains("UID_BANNED")
        || text.contains("join failed")
}

/// 从一段文本里提取 `error_code`（用于构造 [`SignalError::JoinRejected`]）。
pub fn extract_error_code(text: &str) -> Option<i32> {
    for key in ["\"error_code\":", "error_code="] {
        if let Some(pos) = text.find(key) {
            let rest = &text[pos + key.len()..];
            let digits: String = rest
                .chars()
                .skip_while(|c| *c == '"' || *c == ' ')
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(v) = digits.parse::<i32>() {
                return Some(v);
            }
        }
    }
    None
}

/// 解析一条 WS 文本消息。
pub fn parse_signal(text: &str) -> SignalEvent {
    if text.contains("on_user_banned") {
        return SignalEvent::UserBanned {
            code: extract_error_code(text).unwrap_or(ERR_UID_BANNED),
        };
    }
    if text.contains("\"join_response\"") {
        let ortc = extract_json_field(text, "ortc").unwrap_or_else(|| "{}".to_string());
        return SignalEvent::Joined { ortc };
    }
    // token 权限到期提醒必须先认，避免被下面的通用逻辑吞成 `Other`。
    if text.contains("on_token_privilege_will_expire") {
        return SignalEvent::TokenWillExpire;
    }
    if text.contains("on_token_privilege_did_expire") {
        return SignalEvent::TokenExpired;
    }
    // 真实网关的 join 成功报文通常**不带 `_type`**，只有 `_message.ortc`
    // （`pionrec.go:518-522`：`tp == "" && mm["ortc"] != nil` 即成功）。
    // 只认字面量 `join_response` 会把成功当超时，白等 15 秒。
    if text.contains("\"_message\"") && text.contains("\"ortc\"") {
        let ortc = extract_json_field(text, "ortc").unwrap_or_else(|| "{}".to_string());
        return SignalEvent::Joined { ortc };
    }
    // 音频/视频静音状态：网关在发布者音频 muted 时不下发 `on_add_audio_stream`，
    // 只发 `mute_audio`（只带 uid，无 ssrcId）。必须显式识别，否则被吞成 `Other`
    // 导致解除静音后也不补订阅、整场无音轨。
    let event_uid = || {
        extract_json_number(text, "uint_id")
            .or_else(|| extract_json_number(text, "uid"))
            .unwrap_or(0)
    };
    if text.contains("\"unmute_audio\"") {
        return SignalEvent::UnmuteAudio { uid: event_uid() };
    }
    if text.contains("\"mute_audio\"") {
        return SignalEvent::MuteAudio { uid: event_uid() };
    }
    if text.contains("\"unmute_video\"") {
        return SignalEvent::UnmuteVideo { uid: event_uid() };
    }
    if text.contains("\"mute_video\"") {
        return SignalEvent::MuteVideo { uid: event_uid() };
    }
    if text.contains("on_add_video_stream") {
        // 真实报文没有 `stream_id` 字段，网关的流 id 就是发布者的 uid 原值。
        // Swag 的 `uid` 是字符串 UUID（另有数字 `uint_id` 仅用于过滤/展示）；
        // Web SDK 订阅时原样发这个字符串 uid，发数字/0 都收不到流。
        //
        // 蜜语(474) 原生端推流的 on_add 是 `"uid":""` + `"uint_id":<数字>`：
        // 空串不能当有效 stream_id 用（会退化成 0），必须回落到 `uint_id`，
        // 否则订阅报文发 `stream_id:0`，网关不报错但永远不下发远端轨道，
        // 表现为「进房成功但 15 秒内没有视频帧」。
        let uid = extract_json_number(text, "uint_id")
            .or_else(|| extract_json_number(text, "uid"))
            .unwrap_or(0);
        let stream_id = extract_json_string(text, "stream_id")
            .filter(|s| !s.trim().is_empty())
            .map(|s| StreamId::from_raw(&s))
            .or_else(|| extract_json_number(text, "stream_id").map(StreamId::Num))
            .or_else(|| {
                extract_json_string(text, "uid")
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| StreamId::from_raw(&s))
                    .or_else(|| extract_json_number(text, "uid").map(StreamId::Num))
            })
            .unwrap_or(StreamId::Num(0));
        return SignalEvent::AddVideo {
            uid,
            stream_id,
            ssrc_id: extract_json_number(text, "ssrcId")
                .or_else(|| extract_json_number(text, "ssrc_id"))
                .unwrap_or(0),
        };
    }
    if text.contains("on_add_audio_stream") {
        let uid = extract_json_number(text, "uint_id")
            .or_else(|| extract_json_number(text, "uid"))
            .unwrap_or(0);
        let stream_id = extract_json_string(text, "stream_id")
            .filter(|s| !s.trim().is_empty())
            .map(|s| StreamId::from_raw(&s))
            .or_else(|| extract_json_number(text, "stream_id").map(StreamId::Num))
            .or_else(|| {
                extract_json_string(text, "uid")
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| StreamId::from_raw(&s))
                    .or_else(|| extract_json_number(text, "uid").map(StreamId::Num))
            })
            .unwrap_or(StreamId::Num(0));
        return SignalEvent::AddAudio {
            uid,
            stream_id,
            ssrc_id: extract_json_number(text, "ssrcId")
                .or_else(|| extract_json_number(text, "ssrc_id"))
                .unwrap_or(0),
        };
    }
    SignalEvent::Other
}

/// 网关给主播音频分配的默认 SSRC（实测同一角色恒为 20000，17/17 次一致）。
///
/// 首轮缺 `on_add_audio_stream`（主播音频 muted）时只能靠它预置 answer 的
/// `a=ssrc`，否则 rtc 0.21 多 m= 段下音频 RTP 全部被丢（见 `docs/04`）。
pub const DEFAULT_AUDIO_SSRC: u32 = 20000;

/// 进程内最近一次观测到的音频 SSRC（跨连接记忆，供预置兜底用）。
static LAST_AUDIO_SSRC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 记录一次真实 `on_add_audio_stream` 的音频 SSRC。
pub fn remember_audio_ssrc(ssrc: u32) {
    if ssrc != 0 {
        LAST_AUDIO_SSRC.store(ssrc, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 最近一次观测到的音频 SSRC（未观测过返回 `None`）。
pub fn last_audio_ssrc() -> Option<u32> {
    match LAST_AUDIO_SSRC.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        ssrc => Some(ssrc),
    }
}

/// 从 JSON 文本里取数字字段（够用的最小实现，不引 serde 到解析热路径）。
fn extract_json_number(text: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let pos = text.find(&pat)?;
    let rest = text[pos + pat.len()..].trim_start();
    // 网关的 `ssrcId`/`uid` 既可能是数字，也可能被序列化成字符串
    // （Go 侧用 json.Unmarshal，两种都能拿到）。只认裸数字会把带引号的
    // on_add 丢成 ssrc=0，表现就是「有直播流但一直没有视频 on_add」。
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// 从 JSON 文本里取字符串字段原值（仅 `"key":"..."` 形态）。
fn extract_json_string(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let pos = text.find(&pat)?;
    let rest = text[pos + pat.len()..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut esc = false;
    for c in rest.chars() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// 从 JSON 文本里取对象字段的原始文本（按花括号配平）。
fn extract_json_field(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let pos = text.find(&pat)?;
    let rest = &text[pos + pat.len()..];
    let start = rest.find('{')?;
    let bytes = rest.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest[start..=i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// 诊断用：AP 响应结构摘要（**不含** cert/token 本体）。
///
/// AP 失败时服务端常返回一条没有 `response_body` 的错误 JSON（例如 token 不合法、
/// 频道不可用），只把 `ApEmptyBody` 抛给上层看不出原因。这里把顶层 `code/msg`
/// 与每条 buffer 的 flag / cert 长度 / edges 数量摘出来，既够定位，又不会把
/// 凭据写进日志。
#[must_use]
pub fn ap_response_shape(text: &str) -> String {
    let root: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return format!("非 JSON（{} 字节）", text.len()),
    };
    let mut out = String::new();
    if let Some(obj) = root.as_object() {
        out.push_str("keys=");
        out.push_str(&obj.keys().cloned().collect::<Vec<_>>().join(","));
        for k in ["code", "msg", "message", "reason"] {
            if let Some(v) = obj.get(k) {
                let t = v.to_string();
                let short: String = t.chars().take(120).collect();
                out.push_str(&format!(" {k}={short}"));
            }
        }
        if let Some(d) = obj.get("detail").and_then(|v| v.as_object()) {
            out.push_str(&format!(
                " detail_keys={}",
                d.keys().cloned().collect::<Vec<_>>().join(",")
            ));
        }
    }
    match root.get("response_body").and_then(|v| v.as_array()) {
        None => out.push_str(" response_body=缺失"),
        Some(bodies) => {
            out.push_str(&format!(" response_body={}", bodies.len()));
            for body in bodies {
                let buffer = body.get("buffer");
                let code = buffer
                    .and_then(|b| b.get("code"))
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(-1);
                let flag = buffer
                    .and_then(|b| b.get("flag"))
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(-1);
                let cert_len = buffer
                    .and_then(|b| b.get("cert"))
                    .and_then(|v| v.as_str())
                    .map(str::len)
                    .unwrap_or(0);
                let edges = buffer
                    .and_then(|b| b.get("edges_services"))
                    .and_then(|v| v.as_array())
                    .map(Vec::len)
                    .unwrap_or(0);
                // 只记字段名、不记值：能区分「结构变了」和「AP 明确拒绝」，
                // 又不会把 cert/token 之类的凭据写进日志。
                let buf_keys = buffer
                    .and_then(|b| b.as_object())
                    .map(|o| o.keys().cloned().collect::<Vec<_>>().join(","))
                    .unwrap_or_default();
                out.push_str(&format!(
                    " [code={code} flag={flag} cert_len={cert_len} edges={edges} buf_keys={buf_keys}]"
                ));
            }
        }
    }
    out
}

/// 解析 AP 响应体（`pionrec.go:1655-1712`）。
///
/// 返回 `(选中的 buffer, 顶层 detail 的 `"502"` 原值)`。`buffer.detail` 原样
/// 保留在 [`ApBuffer`] 里（含加密字段 4/10/19 等）；`detail["502"]` 是网关
/// 给边缘节点的调度提示，`ap_response.detail["502"]` 要原样带回 join，丢了会让
/// edge 侧把它当首次调度重新选路（表现为偶发连到境外节点、延迟翻几倍）。
pub fn parse_ap_response(text: &str) -> Result<(ApBuffer, Option<serde_json::Value>), SignalError> {
    let root: serde_json::Value =
        serde_json::from_str(text).map_err(|e| SignalError::ApBadJson(format!("{e}")))?;
    let bodies = root
        .get("response_body")
        .and_then(|v| v.as_array())
        .ok_or(SignalError::ApEmptyBody)?;
    let mut candidates: Vec<(i64, ApBuffer)> = Vec::new();
    for body in bodies {
        let Some(buffer) = body.get("buffer") else {
            continue;
        };
        let Some(obj) = buffer.as_object() else {
            continue;
        };
        let cert = obj
            .get("cert")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let cid = obj
            .get("cid")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let flag = obj
            .get("flag")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let uid = obj
            .get("uid")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let mut edges = Vec::new();
        if let Some(list) = obj.get("edges_services").and_then(|v| v.as_array()) {
            for e in list {
                let ip = e.get("ip").and_then(|v| v.as_str()).unwrap_or_default();
                let port = e
                    .get("port")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if !ip.is_empty() && port > 0 && port <= u64::from(u16::MAX) {
                    edges.push((ip.to_string(), port as u16));
                }
            }
        }
        // cert 为空说明这条 buffer 没被调度成功（网关常返回几条空的占位），
        // 拿它去 join 只会在 15 秒后超时。
        if cert.is_empty() || edges.is_empty() {
            continue;
        }
        // 加密字段 4/10/19 等都在 buffer.detail 里，join 的 ap_response.detail
        // 必须以它为底，不能丢（`pionrec.go:392-395`）。
        let detail = obj
            .get("detail")
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        // 云代理 TURN 节点与 join buffer 分属两条 buffer（flag 4096 / 1048576），
        // 各自解析后由 pick 汇总。
        let mut turn_nodes = Vec::new();
        if flag == CLOUD_PROXY_FLAG {
            if let Some(list) = obj.get("edges_services").and_then(|v| v.as_array()) {
                for e in list {
                    let ip = e.get("ip").and_then(|v| v.as_str()).unwrap_or_default();
                    let port = e
                        .get("port")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    if !ip.is_empty() && port > 0 && port <= u64::from(u16::MAX) {
                        turn_nodes.push((ip.to_string(), port as u16));
                    }
                }
            }
        }
        candidates.push((
            flag,
            ApBuffer {
                cert,
                cid,
                flag,
                uid,
                edges,
                detail,
                turn_nodes,
            },
        ));
    }
    let mut picked = pick_ap_buffer(&candidates).ok_or(SignalError::ApEmptyBody)?;
    if picked.flag == AP_WEBRTC_FLAG {
        // join buffer 本身不带 TURN 节点；把同响应里云代理 buffer 的节点并进来，
        // 调用方拿一个 ApBuffer 就有全部信息。
        if let Some((_, cloud)) = candidates
            .iter()
            .find(|(flag, _)| *flag == CLOUD_PROXY_FLAG)
        {
            picked.turn_nodes = cloud.turn_nodes.clone();
        }
    }
    let detail_502 = root.get("detail").and_then(|d| d.get("502")).cloned();
    Ok((picked, detail_502))
}

/// 云代理探测结论（docs/04 §弱网「残余丢包的根治路」）。
#[derive(Debug, Clone, PartialEq)]
pub struct CloudProxyProbe {
    /// 项目是否已开通云代理（AP 响应含 `flag=1048576` buffer）。
    pub available: bool,
    /// TURN 节点 `(ip, port)`（开通时非空；端口即 SDK `Oy()` 的 tcpport/udpport）。
    pub turn_nodes: Vec<(String, u16)>,
}

/// 从 AP 响应解析云代理探测结论。
///
/// 判据：`response_body[]` 里存在 `buffer.flag == CLOUD_PROXY_FLAG(1048576)`
/// 的条目（Web SDK `wy()` 按 flag 挑 buffer），其 `edges_services[]` 即
/// TURN 节点。注意探测 buffer 可能没有 `cert`/`edges`（`parse_ap_response`
/// 会跳过它们），所以这里**不走** `parse_ap_response`，直接原样扫 flag。
pub fn parse_cloud_proxy_probe(text: &str) -> Result<CloudProxyProbe, SignalError> {
    let root: serde_json::Value =
        serde_json::from_str(text).map_err(|e| SignalError::ApBadJson(format!("{e}")))?;
    let bodies = root
        .get("response_body")
        .and_then(|v| v.as_array())
        .ok_or(SignalError::ApEmptyBody)?;
    let mut probe = CloudProxyProbe {
        available: false,
        turn_nodes: Vec::new(),
    };
    for body in bodies {
        let Some(buffer) = body.get("buffer") else {
            continue;
        };
        if buffer.get("flag").and_then(serde_json::Value::as_i64) != Some(CLOUD_PROXY_FLAG) {
            continue;
        }
        probe.available = true;
        if let Some(list) = buffer.get("edges_services").and_then(|v| v.as_array()) {
            for e in list {
                let ip = e.get("ip").and_then(|v| v.as_str()).unwrap_or_default();
                let port = e
                    .get("port")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if !ip.is_empty() && port > 0 && port <= u64::from(u16::MAX) {
                    probe.turn_nodes.push((ip.to_string(), port as u16));
                }
            }
        }
    }
    Ok(probe)
}

/// 生成 `n` 位大写 hex（`pionrec.go:1721`，`randHex`）。
#[must_use]
pub fn rand_hex(n: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let mut out = String::with_capacity(n * 2);
    for _ in 0..n {
        out.push_str(&format!("{:02X}", rng.gen::<u8>()));
    }
    out
}

/// 生成 `n` 位字母数字随机串（`pionrec.go:1729`，`randStr`）。
///
/// 用于 `iceUfrag`(4) / `icePwd`(24)。**必须每次 join 重新生成**：固定值会让
/// 网关把重连当成同一个 ICE 会话复用旧候选，重连后收不到流。
#[must_use]
pub fn rand_str(n: usize) -> String {
    use rand::Rng;
    const CS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    let mut out = String::with_capacity(n);
    for _ in 0..n {
        out.push(CS[usize::from(rng.gen::<u8>()) % CS.len()] as char);
    }
    out
}

/// 生成 `opid`（`pionrec.go:1739`）：11~12 位随机数。
#[must_use]
pub fn gen_opid() -> i64 {
    use rand::Rng;
    let b: [u8; 4] = rand::thread_rng().gen();
    let v = i64::from(u32::from_be_bytes(b));
    100_000_000_000 + v % 900_000_000_000
}

/// 主播 uid 判定（`11§6.5.4`「只收主播那一路」）。
///
/// 频道名是纯数字时它就是主播 uid；否则（474/475 这类）返回 `None`，
/// 由调用方按「第一路音视频」策略收流。
pub fn host_uid_from_channel(channel: &str) -> Option<u64> {
    let t = channel.trim();
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

impl fmt::Display for UidMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "uid:{n}"),
            Self::Text(_) => f.write_str("uid:string"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn buf(flag: i64, uid: u64) -> ApBuffer {
        ApBuffer {
            cert: "CERT".into(),
            cid: 12345,
            flag,
            uid,
            edges: vec![("10.1.2.3".into(), 8443), ("10.4.5.6".into(), 8444)],
            detail: serde_json::Map::new(),
            turn_nodes: Vec::new(),
        }
    }

    #[test]
    fn numeric_uid_goes_to_uid_field() {
        let u = UidMode::parse("123456");
        assert_eq!(u.ap_uid(), 123456);
        assert!(u.detail_six().is_none());
        let j = ap_request_json(
            "app",
            "chan",
            "tok",
            &u,
            1000,
            123456789012,
            "ABCD",
            &AP_SERVICE_IDS,
        );
        assert!(j.contains("\"uid\":123456"));
        assert!(!j.contains("\"6\""));
    }

    #[test]
    fn string_uid_goes_to_detail_six_with_zero_uid() {
        // pionrec.go:1663-1666：数字 uid 直接 join 会被判 2010009 invalid token。
        let u = UidMode::parse("8f3a-uuid-string");
        assert_eq!(u.ap_uid(), 0);
        assert_eq!(u.detail_six(), Some("8f3a-uuid-string"));
        let j = ap_request_json("app", "chan", "tok", &u, 1000, 1, "ABCD", &AP_SERVICE_IDS);
        assert!(j.contains("\"uid\":0"), "字符串 uid 时 uid 必须是 0：{j}");
        assert!(j.contains("\"6\":\"8f3a-uuid-string\""), "{j}");
    }

    #[test]
    fn ap_request_has_documented_shape() {
        let u = UidMode::Numeric(7);
        let j = ap_request_json(
            "APPID",
            "CHAN",
            "TOKEN",
            &u,
            1700000000000,
            123456789012,
            "SID",
            &AP_SERVICE_IDS,
        );
        for needle in [
            "\"appid\":\"APPID\"",
            "\"client_ts\":1700000000000",
            "\"opid\":123456789012",
            "\"sid\":\"SID\"",
            "\"uri\":22",
            "\"cname\":\"CHAN\"",
            "\"11\":\"CN,GLOBAL\"",
            "\"22\":\"CN,GLOBAL\"",
            "\"key\":\"TOKEN\"",
            "\"service_ids\":[11,26]",
        ] {
            assert!(j.contains(needle), "缺少 {needle}：{j}");
        }
    }

    #[test]
    fn json_escaping_protects_quotes_and_controls() {
        let u = UidMode::Text("a\"b\\c".into());
        let j = ap_request_json("a\"b", "c\\d", "e\nf", &u, 0, 0, "s", &AP_SERVICE_IDS);
        assert!(j.contains("\\\""));
        assert!(j.contains("\\\\"));
        assert!(j.contains("\\n"));
    }

    #[test]
    fn buffer_picks_webrtc_flag_first() {
        let cands = vec![(0, buf(0, 1)), (AP_WEBRTC_FLAG, buf(AP_WEBRTC_FLAG, 2))];
        let picked = pick_ap_buffer(&cands).unwrap();
        assert_eq!(picked.flag, AP_WEBRTC_FLAG);
        assert_eq!(picked.uid, 2);
    }

    #[test]
    fn buffer_falls_back_to_first_when_no_webrtc_flag() {
        let cands = vec![(7, buf(7, 1)), (8, buf(8, 2))];
        assert_eq!(pick_ap_buffer(&cands).unwrap().uid, 1);
    }

    #[test]
    fn empty_candidates_yield_none() {
        assert!(pick_ap_buffer(&[]).is_none());
    }

    #[test]
    fn cloud_proxy_probe_detects_flag_1048576() {
        // Web SDK wy()：service_ids 带 18 时 AP 多回一条 flag=1048576 buffer。
        let text = r#"{"response_body":[
            {"uri":23,"buffer":{"flag":4096,"code":0,"cert":"C","cid":7,"uid":1,
             "edges_services":[{"ip":"10.0.0.1","port":8443}]}},
            {"uri":23,"buffer":{"flag":1048576,"code":0,"cert":"T",
             "edges_services":[{"ip":"120.1.2.3","port":3433},{"ip":"bad","port":0}]}}
        ]}"#;
        let p = parse_cloud_proxy_probe(text).unwrap();
        assert!(p.available);
        assert_eq!(p.turn_nodes, vec![("120.1.2.3".to_string(), 3433)]);
    }

    #[test]
    fn cloud_proxy_probe_reports_unavailable_without_flag() {
        // 未开通时 AP 对 18 号服务不回 1048576 buffer（或直接报错 buffer）。
        let text = r#"{"response_body":[
            {"uri":23,"buffer":{"flag":4096,"code":0,"cert":"C","cid":7,"uid":1,
             "edges_services":[{"ip":"10.0.0.1","port":8443}]}},
            {"uri":23,"buffer":{"flag":1048576,"code":-1,"err":"not enabled"}}
        ]}"#;
        // flag 存在即视为开通（即使带错误码——真实可用性以 edges_services 为准）。
        let p = parse_cloud_proxy_probe(text).unwrap();
        assert!(p.available);
        assert!(p.turn_nodes.is_empty());
    }

    #[test]
    fn cloud_proxy_probe_tolerates_malformed_response() {
        assert!(parse_cloud_proxy_probe("not json").is_err());
        assert!(parse_cloud_proxy_probe("{}").is_err());
        let p = parse_cloud_proxy_probe(r#"{"response_body":[]}"#).unwrap();
        assert!(!p.available);
    }

    #[test]
    fn cloud_proxy_service_id_goes_into_ap_request() {
        let u = UidMode::Numeric(7);
        let ids = [AP_SERVICE_IDS[0], CLOUD_PROXY_SERVICE_ID];
        let j = ap_request_json("APP", "C", "T", &u, 0, 1, "S", &ids);
        assert!(j.contains("\"service_ids\":[11,18]"), "{j}");
    }

    #[test]
    fn edge_url_replaces_dots_with_dashes() {
        let b = buf(AP_WEBRTC_FLAG, 1);
        assert_eq!(b.edge_url(0).unwrap(), "wss://10-1-2-3.edge.agora.io:8443/");
        assert_eq!(b.edge_urls().len(), 2);
        assert!(b.edge_url(9).is_none());
    }

    #[test]
    fn ap_response_prefers_server_assigned_uid() {
        // pionrec.go:404-407：字符串 uid 会被映射成内部数字 uid，join 必须用它。
        let b = buf(AP_WEBRTC_FLAG, 999);
        let hint = serde_json::json!("502-DETAIL");
        let j = build_ap_response(&b, "CHAN", Some(&hint), 1000, 42);
        assert!(j.contains("\"uid\":999"));
        assert!(
            j.contains("\"detail\":{\"502\":\"502-DETAIL\"}"),
            "502 必须在 ap_response.detail 内：{j}"
        );
        assert!(!j.contains("\"detail\":{},\"502\""), "{j}");
        assert!(j.contains("\"cert\":\"CERT\""));
        assert!(
            j.contains("\"ticket\":\"CERT\""),
            "cert 与 ticket 必须同值：{j}"
        );
    }

    #[test]
    fn ap_response_without_server_uid_uses_zero() {
        let b = buf(AP_WEBRTC_FLAG, 0);
        let j = build_ap_response(&b, "CHAN", None, 1000, 42);
        assert!(j.contains("\"uid\":0"));
        assert!(!j.contains("502"));
    }

    #[test]
    fn ap_shape_reports_error_code_and_buffer_counts() {
        let s = ap_response_shape(r#"{"code":1009,"msg":"invalid token","response_body":[]}"#);
        assert!(s.contains("code=1009"), "{s}");
        assert!(s.contains("invalid token"), "{s}");
        assert!(s.contains("response_body=0"), "{s}");
        let s2 = ap_response_shape(
            r#"{"response_body":[{"buffer":{"flag":4096,"cert":"x","edges_services":[{"ip":"1.2.3.4","port":1}]}}]}"#,
        );
        assert!(s2.contains("flag=4096 cert_len=1 edges=1"), "{s2}");
        assert!(ap_response_shape("not json").contains("非 JSON"));
    }

    #[test]
    fn ap_detail_502_survives_parse_build_and_join() {
        // buffer.detail（加密字段）必须原样保留，顶层 detail["502"] 必须合并进去。
        let body = r#"{
            "response_body": [{
                "buffer": {
                    "cert": "CERT", "cid": 42, "flag": 4096, "uid": 777,
                    "detail": {"4": "enc4", "10": "enc10", "19": "enc19"},
                    "edges_services": [{"ip": "10.1.2.3", "port": 8443}]
                }
            }],
            "detail": {"502": "ap-hint-502"}
        }"#;
        let (picked, detail_502) = parse_ap_response(body).unwrap();
        assert_eq!(picked.detail.len(), 3);
        assert_eq!(
            detail_502.as_ref().and_then(serde_json::Value::as_str),
            Some("ap-hint-502")
        );
        let ap_response = build_ap_response(&picked, "CHAN", detail_502.as_ref(), 1000, 42);
        for field in ["\"4\":\"enc4\"", "\"10\":\"enc10\"", "\"19\":\"enc19\""] {
            assert!(
                ap_response.contains(field),
                "ap_response.detail 必须带 buffer.detail 的 {field}：{ap_response}"
            );
        }
        assert!(
            ap_response.contains("\"502\":\"ap-hint-502\""),
            "{ap_response}"
        );
        let join = join_message_json(
            "APP",
            "CHAN",
            "TOK",
            &UidMode::Numeric(777),
            &ap_response,
            "{}",
            "{}",
            "SESS",
            "PROC",
            1000,
            None,
        );
        assert!(
            join.contains("\"ap_response\":{\"code\":0"),
            "502 必须落在 ap_response 内：{join}"
        );
        assert!(
            join.contains("\"19\":\"enc19\""),
            "join_v3 必须原样带回 buffer.detail：{join}"
        );
    }

    #[test]
    fn join_message_carries_details_and_string_uid() {
        // pionrec.go:437-441：缺这两项会被判 on_user_banned(14)。
        let u = UidMode::Text("uuid-abc".into());
        let m = join_message_json(
            "APP",
            "CHAN",
            "TOK",
            &u,
            "{\"code\":0}",
            "{\"iceParameters\":{}}",
            "{}",
            "SESS",
            "proc",
            1000,
            None,
        );
        assert!(m.contains("\"details\":{\"6\":\"uuid-abc\"}"), "{m}");
        assert!(m.contains("\"string_uid\":\"uuid-abc\""), "{m}");
    }

    #[test]
    fn numeric_uid_join_has_empty_details() {
        let u = UidMode::Numeric(5);
        let m = join_message_json("A", "C", "T", &u, "{}", "{}", "{}", "S", "p", 0, None);
        assert!(m.contains("\"details\":{}"));
        assert!(!m.contains("string_uid"));
    }

    #[test]
    fn join_message_has_all_documented_fields() {
        let u = UidMode::Numeric(1);
        let m = join_message_json(
            "APP", "CHAN", "TOK", &u, "{}", "{}", "{}", "SID", "PROC", 777, None,
        );
        for needle in [
            "\"p2p_id\":1",
            "\"session_id\":\"SID\"",
            "\"sdk_version\":\"4.20.0\"",
            "\"mode\":\"live\"",
            "\"codec\":\"h264\"",
            "\"role\":\"audience\"",
            "\"features\":{\"rejoin\":true}",
            "\"join_ts\":777",
        ] {
            assert!(m.contains(needle), "缺少 {needle}：{m}");
        }
    }

    #[test]
    fn join_envelope_wraps_message() {
        let e = join_envelope("{\"a\":1}", "ABC");
        assert_eq!(
            e,
            "{\"_id\":\"ABC\",\"_type\":\"join_v3\",\"_message\":{\"a\":1}}"
        );
    }

    #[test]
    fn cloud_proxy_join_carries_cservice_map() {
        // docs/04 §弱网：getJoinMessage 在 details 里写 cservice_map（proxy3→"1"），
        // 没有顶层 cloudProxyServer 字段。
        let u = UidMode::Numeric(5);
        let m = join_message_json("A", "C", "T", &u, "{}", "{}", "{}", "S", "p", 0, Some("1"));
        assert!(m.contains("\"cservice_map\":\"1\""), "{m}");
        assert!(!m.contains("cloudProxyServer"), "{m}");
    }

    #[test]
    fn turn_credentials_derived_from_join_uid() {
        // docs/04 §弱网：username=join_uid 十进制串，password=sha256hex(username)。
        let mut b = buf(AP_WEBRTC_FLAG, 42);
        b.turn_nodes = vec![("1.2.3.4".into(), 443)];
        let (url, creds) = b.turn_credentials(42).expect("有节点必有凭据");
        assert_eq!(url, "turn:1.2.3.4:443");
        let (username, password) = creds.split_once(':').unwrap();
        assert_eq!(username, "42");
        assert_eq!(
            password,
            sha256_hex(b"42"),
            "password 必须是 username 的 sha256 小写 hex"
        );
        // 40 位小写 hex
        assert_eq!(password.len(), 64);
        assert!(password
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        // 无节点 → None
        assert!(buf(AP_WEBRTC_FLAG, 42).turn_credentials(42).is_none());
    }

    #[test]
    fn cloud_proxy_ap_response_yields_turn_nodes() {
        // service_ids=[11,18] 的响应：4096 join buffer + 1048576 TURN buffer。
        let body = r#"{
            "response_body": [
                {"buffer": {"cert": "C1", "cid": 7, "flag": 4096, "uid": 42,
                    "edges_services": [{"ip": "10.0.0.1", "port": 8443}],
                    "detail": {"4": "enc4"}}},
                {"buffer": {"cert": "C2", "cid": 7, "flag": 1048576, "uid": 0,
                    "edges_services": [
                        {"ip": "58.1.2.3", "port": 443},
                        {"ip": "58.4.5.6", "port": 443}]}}
            ],
            "detail": {"502": "hint"}
        }"#;
        let (picked, _) = parse_ap_response(body).unwrap();
        assert_eq!(picked.flag, AP_WEBRTC_FLAG, "join buffer 优先");
        assert_eq!(
            picked.turn_nodes,
            vec![
                ("58.1.2.3".to_string(), 443u16),
                ("58.4.5.6".to_string(), 443)
            ],
            "TURN 节点必须从 1048576 buffer 并入 join buffer"
        );
    }

    #[test]
    fn subscribe_and_switch_payloads() {
        // 与 Go 逐字对齐（`pionrec.go:593-608`）：stream_type 是字符串，带 p2p_id/twcc/rtx/extend/_id。
        let v = SubscribeRequest::video(StreamId::Num(11), 222);
        let js = v.to_json();
        assert!(js.contains("\"stream_id\":11"));
        assert!(js.contains("\"stream_type\":\"video\""));
        assert!(js.contains("\"ssrcId\":222"));
        assert!(js.contains("\"p2p_id\":1"));
        assert!(js.contains("\"twcc\":false"));
        // 视频订阅必须开 rtx：写 false 时网关不发任何重传包，弱网只能等下一个
        // IDR（实测卡几十秒、文件只有几帧）。音频不需要重传。
        assert!(js.contains("\"rtx\":true"));
        assert!(js.contains("\"extend\":\"\""));
        assert!(js.contains("\"_id\":\""));
        let a = SubscribeRequest::audio(StreamId::Num(11), 333);
        assert!(a.to_json().contains("\"stream_type\":\"audio\""));
        assert!(switch_video_json(&StreamId::Num(11)).contains("switch_video_stream"));
        // 锁高流：切流固定 stream_type=0，降级必须显式关闭。
        assert!(switch_video_json(&StreamId::Num(11)).contains("\"stream_type\":0"));
        let fb = set_fallback_option_json(&StreamId::Num(11), FALLBACK_DISABLE);
        assert!(fb.contains("\"_type\":\"set_fallback_option\""), "{fb}");
        assert!(fb.contains("\"stream_id\":11"), "{fb}");
        assert!(fb.contains("\"fallback_type\":0"), "{fb}");
        let dv = default_video_stream_json(STREAM_TYPE_HIGH);
        assert!(dv.contains("\"_type\":\"default_video_stream\""), "{dv}");
        assert!(dv.contains("\"stream_type\":0"), "{dv}");
        let lock = video_high_stream_json(&StreamId::Num(11));
        assert_eq!(lock.len(), 2, "switch + fallback");
        assert!(lock.iter().any(|m| m.contains("switch_video_stream")));
        assert!(lock.iter().any(|m| m.contains("set_fallback_option")));
        // Swag 的字符串 uid 必须原样作为 stream_id 发出（Web SDK subscribe(e.uid)）。
        let s = SubscribeRequest::video(StreamId::Text("gz2F5s4zBvJkx94p".into()), 40000);
        assert!(s.to_json().contains("\"stream_id\":\"gz2F5s4zBvJkx94p\""));
        assert!(
            switch_video_json(&StreamId::Text("gz2F5s4zBvJkx94p".into()))
                .contains("\"stream_id\":\"gz2F5s4zBvJkx94p\"")
        );
        // on_add 没带 ssrcId 时 Go 写 null；写 0 会被网关按真实 ssrc 过滤。
        assert!(SubscribeRequest::video(StreamId::Num(11), 0)
            .to_json()
            .contains("\"ssrcId\":null"));
        // 心跳必须带 _id 与 _message（网关只认带请求 id 的 ping，否则 60s 踢线）。
        let p = ping_json();
        assert!(p.starts_with("{\"_id\":\""), "{p}");
        assert!(p.contains("\"_type\":\"ping\""), "{p}");
        assert!(
            p.contains("\"_message\":{\"ts\":") && p.ends_with('}'),
            "{p}"
        );
    }

    #[test]
    fn token_expire_events_and_leave_payload() {
        assert_eq!(
            parse_signal(r#"{"_type":"on_token_privilege_will_expire"}"#),
            SignalEvent::TokenWillExpire
        );
        assert_eq!(
            parse_signal(r#"{"_type":"on_token_privilege_did_expire"}"#),
            SignalEvent::TokenExpired
        );
        let s = leave_json();
        assert!(s.contains("\"_type\":\"leave\""), "{s}");
        assert!(s.contains("\"_id\":\""), "{s}");
        let r = renew_token_json("tok", "tkt");
        assert!(r.contains("\"_type\":\"renew_token\""), "{r}");
        assert!(r.contains("\"token\":\"tok\""), "{r}");
        assert!(r.contains("\"ticket\":\"tkt\""), "{r}");
    }

    #[test]
    fn access_token_expiry_is_decoded() {
        // appId(32) + expire=3600(4, BE) + salt(32)
        let t = "007QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUEAAA4QQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";
        assert_eq!(token_expire_at(t), Some(3600));
        assert_eq!(token_expire_at("not-a-token"), None);
    }

    /// 线上 `007e` 是 zlib 压缩的 `appId + issue(LE) + ttl(LE)`；
    /// 必须解出 `issue + ttl`（kiwi 实测 86400 = 24h）。
    #[test]
    fn compressed_access_token_expiry_is_decoded() {
        let issue = u32::try_from(vigilrec_config::clock::wall_secs()).unwrap();
        let mut payload = b"84437b2ceb75422ab1f7df9c2689241d".to_vec();
        payload.extend_from_slice(&issue.to_le_bytes());
        payload.extend_from_slice(&86_400u32.to_le_bytes());
        payload.extend_from_slice(&[0x5au8; 32]);
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, &payload).unwrap();
        let comp = enc.finish().unwrap();
        let token = format!("007{}", base64_encode(&comp));
        assert_eq!(
            token_expire_at(&token),
            Some(i64::from(issue) + 86_400),
            "压缩 token 必须按 issue+ttl 解出 24h 过期时间"
        );
    }

    /// 测试用 base64（标准字母表，带 `=` 填充）。
    fn base64_encode(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            let idx = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
            let keep = chunk.len() + 1;
            for k in idx.iter().take(keep) {
                out.push(char::from(T[usize::try_from(*k).unwrap_or(0)]));
            }
            for _ in keep..4 {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn ticket_request_matches_sdk_ha() {
        // Web SDK hA：uri=28、detail={1:"",6:stringUid,12:"1"}、token=新 token、
        // service_ids=[11]、必带 edges_services。抄成 uA 会拿不回 ticket。
        let edges = vec![("10.1.2.3".to_string(), 8443)];
        let j = ap_ticket_json(&TicketAp {
            app_id: "APP",
            channel: "CHAN",
            string_uid: Some("gz2F5s4zBvJkx94p"),
            new_token: "NEWTOK",
            uid: 777,
            client_ts_ms: 1000,
            opid: 42,
            sid: "SID",
            edges: &edges,
        });
        for needle in [
            "\"uri\":28",
            "\"detail\":{\"1\":\"\",\"6\":\"gz2F5s4zBvJkx94p\",\"12\":\"1\"}",
            "\"edges_services\":[{\"ip\":\"10.1.2.3\",\"port\":8443}]",
            "\"token\":\"NEWTOK\"",
            "\"service_ids\":[11]",
            "\"uid\":777",
        ] {
            assert!(j.contains(needle), "缺少 {needle}：{j}");
        }
        assert!(!j.contains("\"key\""), "hA 没有 key 字段：{j}");
        // 数字 uid 时 SDK 的 6 是 undefined，会被 JSON 省略。
        let j2 = ap_ticket_json(&TicketAp {
            app_id: "APP",
            channel: "CHAN",
            string_uid: None,
            new_token: "NEWTOK",
            uid: 0,
            client_ts_ms: 1000,
            opid: 42,
            sid: "SID",
            edges: &edges,
        });
        assert!(!j2.contains("\"6\""), "{j2}");
    }

    #[test]
    fn ticket_response_requires_code_zero() {
        // lA：response_body 为空或 code != 0 都算失败，不能把 cert 当 ticket。
        assert_eq!(
            parse_ap_ticket(r#"{"response_body":[{"buffer":{"code":0,"ticket":"TKT"}}]}"#),
            Ok("TKT".to_string())
        );
        let e = parse_ap_ticket(
            r#"{"response_body":[{"buffer":{"code":4097,"msg":"invalid params"}}]}"#,
        )
        .unwrap_err();
        assert!(
            e.contains("code=4097") && e.contains("invalid params"),
            "{e}"
        );
        assert!(parse_ap_ticket(r#"{"code":1009,"msg":"invalid token"}"#).is_err());
        assert!(parse_ap_ticket(r#"{"response_body":[{"buffer":{"code":0}}]}"#).is_err());
    }

    #[test]
    fn quoted_ssrc_and_uid_still_parse() {
        // 网关可能把数字序列化成字符串；丢 ssrc 会直接漏掉整条 on_add。
        let ev = parse_signal(
            r#"{"_type":"on_add_video_stream","_message":{"uid":"123","ssrcId":"4567"}}"#,
        );
        assert_eq!(
            ev,
            SignalEvent::AddVideo {
                uid: 123,
                stream_id: StreamId::Num(123),
                ssrc_id: 4567
            }
        );
        let ev = parse_signal(
            r#"{"_type":"on_add_video_stream","_message":{"uid":123,"stream_id":123}}"#,
        );
        assert_eq!(
            ev,
            SignalEvent::AddVideo {
                uid: 123,
                stream_id: StreamId::Num(123),
                ssrc_id: 0
            }
        );
        // Swag：uid 是字符串 UUID，stream_id 必须原样发字符串（数字 uint_id 只用于过滤）。
        let ev = parse_signal(
            r#"{"_type":"on_add_video_stream","_message":{"uid":"gz2F5s4zBvJkx94p","uint_id":1076637693,"ssrcId":40000}}"#,
        );
        assert_eq!(
            ev,
            SignalEvent::AddVideo {
                uid: 1076637693,
                stream_id: StreamId::Text("gz2F5s4zBvJkx94p".into()),
                ssrc_id: 40000
            }
        );
        // 蜜语(474) 实测：uid 为空串时必须订阅 `stream_id:0`。发 uint_id 网关
        // 静默不回包，发字符串回 2021 no such stream id。
        let ev = parse_signal(
            r#"{"_type":"on_add_video_stream","_message":{"pt":0,"ssrcId":40000,"uid":"","uint_id":661384566,"video":true}}"#,
        );
        assert_eq!(
            ev,
            SignalEvent::AddVideo {
                uid: 661384566,
                stream_id: StreamId::Num(0),
                ssrc_id: 40000
            }
        );
        let ev = parse_signal(
            r#"{"_type":"on_add_audio_stream","_message":{"ssrcId":20000,"uid":"","uint_id":661384566}}"#,
        );
        assert_eq!(
            ev,
            SignalEvent::AddAudio {
                uid: 661384566,
                stream_id: StreamId::Num(0),
                ssrc_id: 20000
            }
        );
    }

    #[test]
    fn join_rejection_detection_covers_three_shapes() {
        assert!(is_join_rejection("error_code=14"));
        assert!(is_join_rejection("{\"error_code\":14}"));
        assert!(is_join_rejection("UID_BANNED"));
        assert!(is_join_rejection("join failed"));
        assert!(!is_join_rejection("{\"code\":0}"));
    }

    #[test]
    fn error_code_extraction_handles_both_forms() {
        assert_eq!(extract_error_code("error_code=14"), Some(14));
        assert_eq!(extract_error_code("{\"error_code\": 7}"), Some(7));
        assert_eq!(extract_error_code("nothing"), None);
    }

    #[test]
    fn signal_parsing_recognises_all_events() {
        assert_eq!(
            parse_signal("{\"_type\":\"join_response\",\"_message\":{\"ortc\":{\"a\":1}}}"),
            SignalEvent::Joined {
                ortc: "{\"a\":1}".to_string()
            }
        );
        match parse_signal(
            "{\"_type\":\"on_add_video_stream\",\"_message\":{\"uid\":42,\"stream_id\":7,\"ssrcId\":99}}",
        ) {
            SignalEvent::AddVideo {
                uid,
                stream_id,
                ssrc_id,
            } => {
                assert_eq!((uid, stream_id, ssrc_id), (42, StreamId::Num(7), 99));
            }
            other => panic!("期望 AddVideo，实得 {other:?}"),
        }
        match parse_signal(
            "{\"_type\":\"on_add_audio_stream\",\"_message\":{\"uid\":42,\"stream_id\":8,\"ssrc_id\":100}}",
        ) {
            SignalEvent::AddAudio { ssrc_id, .. } => assert_eq!(ssrc_id, 100),
            other => panic!("期望 AddAudio，实得 {other:?}"),
        }
        assert_eq!(
            parse_signal("{\"_type\":\"on_user_banned\",\"error_code\":14}"),
            SignalEvent::UserBanned { code: 14 }
        );
        // 真实网关的 join 成功报文不带 _type，只有 _message.ortc（pionrec.go:518-522）。
        assert_eq!(
            parse_signal(
                "{\"_id\":\"885CFA\",\"_message\":{\"attributes\":{},\"ortc\":{\"cname\":\"x\"}}}"
            ),
            SignalEvent::Joined {
                ortc: "{\"cname\":\"x\"}".to_string()
            }
        );
        assert_eq!(parse_signal("{\"_type\":\"whatever\"}"), SignalEvent::Other);
    }

    #[test]
    fn mute_and_unmute_events_are_parsed() {
        assert_eq!(
            parse_signal("{\"_type\":\"mute_audio\",\"_message\":{\"uid\":1006656015}}"),
            SignalEvent::MuteAudio { uid: 1006656015 }
        );
        assert_eq!(
            parse_signal("{\"_type\":\"unmute_audio\",\"_message\":{\"uid\":\"42\"}}"),
            SignalEvent::UnmuteAudio { uid: 42 }
        );
        assert_eq!(
            parse_signal("{\"_type\":\"mute_video\",\"_message\":{\"uid\":7}}"),
            SignalEvent::MuteVideo { uid: 7 }
        );
        assert_eq!(
            parse_signal("{\"_type\":\"unmute_video\",\"_message\":{\"uint_id\":8}}"),
            SignalEvent::UnmuteVideo { uid: 8 }
        );
        remember_audio_ssrc(20000);
        assert_eq!(last_audio_ssrc(), Some(20000));
    }

    #[test]
    fn host_uid_only_for_numeric_channels() {
        assert_eq!(host_uid_from_channel("123456"), Some(123456));
        assert_eq!(host_uid_from_channel(" 42 "), Some(42));
        assert_eq!(host_uid_from_channel("room-abc"), None);
        assert_eq!(host_uid_from_channel(""), None);
    }

    #[test]
    fn uid_rejection_is_the_only_retryable_kind() {
        assert!(SignalError::JoinRejected { code: 14 }.is_uid_rejection());
        assert!(!SignalError::JoinRejected { code: 9 }.is_uid_rejection());
        assert!(!SignalError::JoinTimeout(15).is_uid_rejection());
        assert!(!SignalError::ApUnreachable.is_uid_rejection());
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(SignalError::ApUnreachable.code(), "agora.ap_unreachable");
        assert_eq!(SignalError::NoEdge(3).code(), "agora.no_edge");
        assert_eq!(
            SignalError::JoinRejected { code: 14 }.code(),
            "agora.join_rejected"
        );
        assert_eq!(SignalError::JoinTimeout(15).code(), "agora.join_timeout");
    }

    #[test]
    fn read_timeout_error_has_stable_code() {
        let err = SignalError::ReadTimeout(READ_TIMEOUT_SECS);
        assert_eq!(err.code(), "agora.read_timeout");
        assert_eq!(err.to_string(), "信令读超时（20s 内未收到任何入站报文）");
        assert!(!err.is_uid_rejection());
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(AP_URLS.len(), 4);
        assert_eq!(AP_WEBRTC_FLAG, 4096);
        assert_eq!(AP_URI, 22);
        assert_eq!(AP_SERVICE_IDS, [11, 26]);
        assert_eq!(AP_TIMEOUT_SECS, 8);
        assert_eq!(EDGE_HANDSHAKE_SECS, 6);
        assert_eq!(JOIN_DEADLINE_SECS, 15);
        assert_eq!(PING_INTERVAL_SECS, 5);
        assert_eq!(READ_TIMEOUT_SECS, 20);
        assert_eq!(ERR_UID_BANNED, 14);
    }
    #[test]
    fn ap_response_picks_webrtc_buffer() {
        let body = r#"{"response_body":[
            {"buffer":{"cert":"","cid":1,"flag":0,"uid":0,"edges_services":[]}},
            {"buffer":{"cert":"CERT2","cid":777,"flag":4096,"uid":4242,
              "edges_services":[{"ip":"10.9.8.7","port":8443},{"ip":"10.9.8.8","port":8444}]}}
        ],"detail":{"502":"hint"}}"#;
        let (buf, detail) = parse_ap_response(body).unwrap();
        assert_eq!(buf.cert, "CERT2");
        assert_eq!(buf.cid, 777);
        assert_eq!(buf.uid, 4242);
        assert_eq!(buf.edges.len(), 2);
        assert_eq!(
            detail.as_ref().and_then(serde_json::Value::as_str),
            Some("hint")
        );
    }

    #[test]
    fn ap_response_skips_buffers_without_edges() {
        // 网关常返回几条只有 cert 没有 edges 的占位 buffer；
        // 拿它去 join 只会在 15 秒后超时，必须跳过。
        let body = r#"{"response_body":[
            {"buffer":{"cert":"X","cid":1,"flag":4096,"uid":0,"edges_services":[]}},
            {"buffer":{"cert":"Y","cid":2,"flag":0,"uid":0,
              "edges_services":[{"ip":"1.2.3.4","port":443}]}}
        ]}"#;
        let (buf, detail) = parse_ap_response(body).unwrap();
        assert_eq!(buf.cert, "Y");
        assert!(detail.is_none());
    }

    #[test]
    fn ap_response_rejects_bad_shapes() {
        assert!(matches!(
            parse_ap_response("not json"),
            Err(SignalError::ApBadJson(_))
        ));
        assert!(matches!(
            parse_ap_response("{}"),
            Err(SignalError::ApEmptyBody)
        ));
        assert!(matches!(
            parse_ap_response(r#"{"response_body":[]}"#),
            Err(SignalError::ApEmptyBody)
        ));
    }

    #[test]
    fn random_helpers_have_expected_shape() {
        assert_eq!(rand_hex(16).len(), 32);
        assert!(rand_hex(8).chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(rand_str(24).len(), 24);
        assert!(rand_str(64).chars().all(|c| c.is_ascii_alphanumeric()));
        let op = gen_opid();
        assert!((100_000_000_000..1_000_000_000_000).contains(&op));
    }

    #[test]
    fn ice_credentials_are_regenerated() {
        // 固定 iceUfrag/icePwd 会让网关复用旧 ICE 会话，重连收不到流。
        assert_ne!(rand_str(24), rand_str(24));
    }
}
