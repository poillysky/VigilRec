//! 服务端 offer SDP 构造（`11§6.5.3`）。
//!
//! 逐字段对齐 `refs/girlcams/app/internal/agora/pionsdp.go` 的 `buildServerOffer`。
//! Agora gateway 当 offerer（`ice-lite` / `setup:active` / `sendonly`），本地
//! `webrtc-rs` 当 answerer。手工拼而不让 `webrtc-rs` 生成 offer，是因为服务端
//! ortc 里带的 `iceParameters`/`dtlsParameters` 必须原样出现在 offer 里，
//! 否则 gateway 会认为 SDP 与自己下发的 ortc 不是同一场协商。
//!
//! ## 为什么必须声明 `packetization-mode=1` 与 RTX 轨
//!
//! - **`packetization-mode=1`**：FU-A 分包依赖它。缺了它 gateway 只发单 NAL，
//!   而 Agora 的 H264 帧普遍超过 MTU，表现为「收到流但每帧都不完整」。
//! - **RTX（`a=rtpmap:103 rtx/90000` + `apt=102`）**：声明后 SFU 才会按 NACK
//!   发重传包。不声明则丢包永久缺失，弱网下整段花屏。

use std::fmt;

/// 视频 payload type（`11§6.5.3`，H264）。
pub const PT_H264: u16 = 102;
/// 视频 RTX payload type。
pub const PT_RTX: u16 = 103;
/// 音频 payload type（Opus）。
pub const PT_OPUS: u16 = 111;
/// H264 profile-level-id（`42001f` = baseline 3.1）。
pub const H264_PROFILE_LEVEL_ID: &str = "42001f";
/// 默认 DTLS 指纹算法。
pub const DEFAULT_FINGERPRINT_ALGO: &str = "sha-256";
/// SDP 会话名（对齐 gateway 期望值）。
pub const SESSION_NAME: &str = "AgoraGateway";

/// transport-wide congestion control 的 SDP 扩展 URI（`a=extmap:4`）。
pub const TWCC_EXT_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

/// ICE 参数（来自 `ortc.iceParameters`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceParameters {
    /// `iceUfrag`。
    pub ufrag: String,
    /// `icePwd`。
    pub pwd: String,
    /// `candidates[]` 的 `(ip, port, priority)`。
    pub candidates: Vec<(String, u16, u32)>,
}

impl IceParameters {
    /// 新建（无 candidate）。
    pub fn new(ufrag: impl Into<String>, pwd: impl Into<String>) -> Self {
        Self {
            ufrag: ufrag.into(),
            pwd: pwd.into(),
            candidates: Vec::new(),
        }
    }

    /// 加一个 candidate。
    #[must_use]
    pub fn with_candidate(mut self, ip: impl Into<String>, port: u16, priority: u32) -> Self {
        self.candidates.push((ip.into(), port, priority));
        self
    }

    /// 是否完整（ufrag/pwd 都非空）。
    pub fn is_complete(&self) -> bool {
        !self.ufrag.is_empty() && !self.pwd.is_empty()
    }
}

/// SDP 构造错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SdpError {
    /// ICE 参数缺失。
    #[error("ortc.iceParameters 不完整（ufrag 或 pwd 为空）")]
    MissingIce,
    /// DTLS 指纹缺失。
    #[error("ortc.dtlsParameters.fingerprints 为空")]
    MissingFingerprint,
    /// 没有 candidate。
    ///
    /// 没有 candidate 的 offer 是**合法但无用**的：gateway 收到后不会回
    /// answer，表现为「join 成功但一直没流」。这里直接报错而不是发出去等超时。
    #[error("ortc.iceParameters.candidates 为空")]
    MissingCandidate,
}

impl SdpError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingIce => "agora.sdp_missing_ice",
            Self::MissingFingerprint => "agora.sdp_missing_fingerprint",
            Self::MissingCandidate => "agora.sdp_missing_candidate",
        }
    }
}

/// 构造服务端 offer SDP。
///
/// `fingerprint` 是 `ortc.dtlsParameters.fingerprints[0]` 的 `fingerprint` 值，
/// `algo` 是 `hashFunction`（缺省按 `sha-256`）。
pub fn build_server_offer(
    ice: &IceParameters,
    fingerprint: &str,
    algo: Option<&str>,
) -> Result<String, SdpError> {
    if !ice.is_complete() {
        return Err(SdpError::MissingIce);
    }
    if fingerprint.trim().is_empty() {
        return Err(SdpError::MissingFingerprint);
    }
    if ice.candidates.is_empty() {
        return Err(SdpError::MissingCandidate);
    }
    let algo = algo.unwrap_or(DEFAULT_FINGERPRINT_ALGO);

    let mut s = String::with_capacity(2048);
    s.push_str("v=0\r\n");
    s.push_str("o=- 0 2 IN IP4 0.0.0.0\r\n");
    s.push_str(&format!("s={SESSION_NAME}\r\n"));
    s.push_str("t=0 0\r\n");
    s.push_str("a=group:BUNDLE audio video\r\n");
    s.push_str("a=ice-lite\r\n");

    // ---- audio ----
    s.push_str(&format!("m=audio 9 UDP/TLS/RTP/SAVPF {PT_OPUS}\r\n"));
    s.push_str("c=IN IP4 0.0.0.0\r\n");
    // `a=rtcp:` 与 `a=rtcp-mux` 并存是浏览器的实际形态（参考实现只写前者）。
    // 只写 `a=rtcp:` 时 webrtc-rs 会另起一条 RTCP 通道，而 gateway 只监听
    // mux 端口，表现为「ICE 连上但收不到任何 RTCP」。
    s.push_str("a=rtcp:9 IN IP4 0.0.0.0\r\n");
    s.push_str("a=sendonly\r\n");
    s.push_str("a=mid:audio\r\n");
    push_ice_and_dtls(&mut s, ice, fingerprint, algo);
    s.push_str(&format!("a=rtpmap:{PT_OPUS} opus/48000/2\r\n"));
    s.push_str(&format!("a=fmtp:{PT_OPUS} minptime=10;useinbandfec=1\r\n"));
    s.push_str("a=rtcp-mux\r\n");

    // ---- video ----
    s.push_str(&format!(
        "m=video 9 UDP/TLS/RTP/SAVPF {PT_H264} {PT_RTX}\r\n"
    ));
    s.push_str("c=IN IP4 0.0.0.0\r\n");
    s.push_str("a=rtcp:9 IN IP4 0.0.0.0\r\n");
    s.push_str("a=sendonly\r\n");
    s.push_str("a=mid:video\r\n");
    // transport-wide-cc 扩展：不声明它 answerer 就不会回 transport-cc 反馈，
    // 网关侧按「无拥塞信号」降到最低码率，画面糊成一片但连接一切正常。
    s.push_str(&format!("a=extmap:4 {TWCC_EXT_URI}\r\n"));
    push_ice_and_dtls(&mut s, ice, fingerprint, algo);
    s.push_str(&format!("a=rtpmap:{PT_H264} H264/90000\r\n"));
    // packetization-mode=1 是 FU-A 分包的前提。
    s.push_str(&format!(
        "a=fmtp:{PT_H264} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={H264_PROFILE_LEVEL_ID}\r\n"
    ));
    for fb in ["nack", "nack pli", "ccm fir", "goog-remb", "transport-cc"] {
        s.push_str(&format!("a=rtcp-fb:{PT_H264} {fb}\r\n"));
    }
    // RTX 重传轨：声明后 SFU 才按 NACK 发重传。
    s.push_str(&format!("a=rtpmap:{PT_RTX} rtx/90000\r\n"));
    s.push_str(&format!("a=fmtp:{PT_RTX} apt={PT_H264}\r\n"));
    s.push_str("a=rtcp-mux\r\n");

    Ok(s)
}

fn push_ice_and_dtls(s: &mut String, ice: &IceParameters, fingerprint: &str, algo: &str) {
    s.push_str(&format!("a=ice-ufrag:{}\r\n", ice.ufrag));
    s.push_str(&format!("a=ice-pwd:{}\r\n", ice.pwd));
    s.push_str(&format!("a=fingerprint:{algo} {fingerprint}\r\n"));
    // gateway 是 ice-lite，DTLS 由它主动发起握手 → 本地 setup:active。
    s.push_str("a=setup:active\r\n");
    for (ip, port, prio) in &ice.candidates {
        s.push_str(&format!(
            "a=candidate:udpcandidate 1 udp {prio} {ip} {port} typ host\r\n"
        ));
    }
}

/// 远端媒体信息（订阅后由 `on_add_*` 下发，写进 answer 的 `a=ssrc`）。
#[derive(Debug, Clone, Default)]
pub struct RemoteMedia {
    /// 音频 SSRC。
    pub audio_ssrc: Option<u32>,
    /// 视频 SSRC。
    pub video_ssrc: Option<u32>,
    /// 对端 cname（`on_add_*` 的 `cname`）。
    pub cname: String,
}

/// 构造远端 answer SDP（本地是 offerer）。
///
/// 与 [`build_server_offer`] 的区别只在「谁是 offerer」：Agora Web SDK 的标准流程是
/// **客户端先 offer**（recvonly 音视频），把本地 ortc（ICE/DTLS/能力）放进 join_v3；
/// 网关的 ortc 只当作 **answer 素材**（ICE 凭据、指纹、候选、`setup`），
/// 由客户端合成本地 offer 对应的 answer SDP 再 `set_remote_description(answer)`。
///
/// `audio_mid`/`video_mid` 必须取自本地 offer 的 `a=mid:`，否则 webrtc-rs 会把
/// answer 的 m= 段当成新增段而拒绝。方向固定 `sendonly`（本地 offer 是 recvonly）。
/// `media` 里的 SSRC 会写成 `a=ssrc:`——rtc 0.21 只按它把入站 RTP 绑到 receiver track。
///
/// # Errors
///
/// 同 [`build_server_offer`]。
pub fn build_remote_answer(
    ice: &IceParameters,
    fingerprint: &str,
    algo: Option<&str>,
    audio_mid: &str,
    video_mid: &str,
    media: &RemoteMedia,
) -> Result<String, SdpError> {
    if !ice.is_complete() {
        return Err(SdpError::MissingIce);
    }
    if fingerprint.trim().is_empty() {
        return Err(SdpError::MissingFingerprint);
    }
    if ice.candidates.is_empty() {
        return Err(SdpError::MissingCandidate);
    }
    let algo = algo.unwrap_or(DEFAULT_FINGERPRINT_ALGO);

    let mut s = String::with_capacity(2048);
    s.push_str("v=0\r\n");
    s.push_str("o=- 0 0 IN IP4 127.0.0.1\r\n");
    s.push_str(&format!("s={SESSION_NAME}\r\n"));
    s.push_str("t=0 0\r\n");
    s.push_str(&format!("a=group:BUNDLE {audio_mid} {video_mid}\r\n"));
    s.push_str("a=ice-lite\r\n");

    // ---- audio（远端 sendonly，本地 recvonly）----
    s.push_str(&format!("m=audio 9 UDP/TLS/RTP/SAVPF {PT_OPUS}\r\n"));
    s.push_str("c=IN IP4 0.0.0.0\r\n");
    s.push_str("a=rtcp:9 IN IP4 0.0.0.0\r\n");
    s.push_str("a=sendonly\r\n");
    s.push_str(&format!("a=mid:{audio_mid}\r\n"));
    push_ice_and_dtls(&mut s, ice, fingerprint, algo);
    s.push_str(&format!("a=rtpmap:{PT_OPUS} opus/48000/2\r\n"));
    s.push_str(&format!("a=fmtp:{PT_OPUS} minptime=10;useinbandfec=1\r\n"));
    s.push_str("a=rtcp-mux\r\n");
    if let Some(ssrc) = media.audio_ssrc {
        push_ssrc(&mut s, ssrc, &media.cname, "audio");
    }

    // ---- video ----
    // 必须同时声明 H264 与 RTX：只给 102 时网关认为我们不接受重传，协商过的
    // nack/nack pli 等于空转，弱网下一个 FU-A 帧丢一个包就整帧作废（对齐
    // `refs/girlcams/app/internal/agora/pionsdp.go:77-92`）。
    s.push_str(&format!(
        "m=video 9 UDP/TLS/RTP/SAVPF {PT_H264} {PT_RTX}\r\n"
    ));
    s.push_str("c=IN IP4 0.0.0.0\r\n");
    s.push_str("a=rtcp:9 IN IP4 0.0.0.0\r\n");
    s.push_str("a=sendonly\r\n");
    s.push_str(&format!("a=mid:{video_mid}\r\n"));
    push_ice_and_dtls(&mut s, ice, fingerprint, algo);
    s.push_str(&format!("a=rtpmap:{PT_H264} H264/90000\r\n"));
    s.push_str(&format!(
        "a=fmtp:{PT_H264} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={H264_PROFILE_LEVEL_ID}\r\n"
    ));
    for fb in ["nack", "nack pli", "ccm fir", "goog-remb"] {
        s.push_str(&format!("a=rtcp-fb:{PT_H264} {fb}\r\n"));
    }
    s.push_str(&format!("a=rtpmap:{PT_RTX} rtx/90000\r\n"));
    s.push_str(&format!("a=fmtp:{PT_RTX} apt={PT_H264}\r\n"));
    s.push_str("a=rtcp-mux\r\n");
    if let Some(ssrc) = media.video_ssrc {
        push_ssrc(&mut s, ssrc, &media.cname, "video");
    }

    Ok(s)
}

/// 写 `a=ssrc`：webrtc-rs 靠它把入站 SSRC 绑定到 receiver track。
///
/// 浏览器可以靠 MID 扩展头按 m= 段分发，rtc 0.21 的 endpoint 只按 track 的
/// SSRC 匹配（`find_track_id`），SDP 里没有 `a=ssrc` 时所有 RTP 都会被
/// `drop rtp packet ssrc = N` 丢掉——这正是「传输层有字节、`on_track` 不触发」的根因。
fn push_ssrc(s: &mut String, ssrc: u32, cname: &str, kind: &str) {
    s.push_str(&format!("a=ssrc:{ssrc} cname:{cname}\r\n"));
    s.push_str(&format!(
        "a=ssrc:{ssrc} msid:{} {kind}\r\n",
        if cname.is_empty() { "agora" } else { cname }
    ));
}

/// 从本地 offer SDP 里取 ICE 凭据 `(ufrag, pwd)`。
pub fn local_ice_credentials(sdp: &str) -> Option<(String, String)> {
    let ufrag = sdp.lines().find_map(|l| l.strip_prefix("a=ice-ufrag:"))?;
    let pwd = sdp.lines().find_map(|l| l.strip_prefix("a=ice-pwd:"))?;
    Some((ufrag.trim().to_string(), pwd.trim().to_string()))
}

/// 从本地 offer SDP 里取 DTLS 指纹 `(algo, fingerprint)`。
pub fn local_dtls_fingerprint(sdp: &str) -> Option<(String, String)> {
    let rest = sdp.lines().find_map(|l| l.strip_prefix("a=fingerprint:"))?;
    let (algo, fp) = rest.split_once(' ')?;
    Some((algo.trim().to_string(), fp.trim().to_string()))
}

/// 从 SDP 里取每个 m= 段的 `(kind, mid)`（按出现顺序）。
pub fn media_mids(sdp: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("m=") {
            let kind = rest.split_whitespace().next().unwrap_or("").to_string();
            out.push((kind, String::new()));
        } else if let Some(mid) = line.strip_prefix("a=mid:") {
            if let Some(last) = out.last_mut() {
                last.1 = mid.trim().to_string();
            }
        }
    }
    out
}

/// SDP 里某个媒体段的行（诊断/校验用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSection {
    /// `audio` 或 `video`。
    pub kind: String,
    /// 声明的 payload type 列表。
    pub payload_types: Vec<u16>,
}

/// 从 SDP 文本里提取媒体段（**给测试与装配校验用**，不是解析器）。
pub fn media_sections(sdp: &str) -> Vec<MediaSection> {
    let mut out: Vec<MediaSection> = Vec::new();
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("m=") {
            let mut parts = rest.split_whitespace();
            let kind = parts.next().unwrap_or("").to_string();
            let _port = parts.next();
            let _proto = parts.next();
            let pts = parts.filter_map(|p| p.parse::<u16>().ok()).collect();
            out.push(MediaSection {
                kind,
                payload_types: pts,
            });
        }
    }
    out
}

/// SDP 里是否声明了 RTX 重传轨。
pub fn declares_rtx(sdp: &str) -> bool {
    sdp.contains(&format!("a=rtpmap:{PT_RTX} rtx/90000"))
        && sdp.contains(&format!("a=fmtp:{PT_RTX} apt={PT_H264}"))
}

/// SDP 里是否声明了 `packetization-mode=1`。
pub fn declares_fu_a(sdp: &str) -> bool {
    sdp.contains("packetization-mode=1")
}

impl fmt::Display for MediaSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{:?}", self.kind, self.payload_types)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ice() -> IceParameters {
        IceParameters::new("ufrag1", "pwd-with-enough-length-24")
            .with_candidate("10.1.2.3", 8443, 2130706431)
    }

    #[test]
    fn offer_has_documented_header() {
        let sdp = build_server_offer(&ice(), "AA:BB:CC", None).unwrap();
        assert!(sdp.starts_with("v=0\r\n"));
        assert!(sdp.contains("o=- 0 2 IN IP4 0.0.0.0\r\n"));
        assert!(sdp.contains("s=AgoraGateway\r\n"));
        assert!(sdp.contains("t=0 0\r\n"));
        assert!(sdp.contains("a=group:BUNDLE audio video\r\n"));
        assert!(sdp.contains("a=ice-lite\r\n"));
    }

    #[test]
    fn audio_section_matches_doc() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(sdp.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"));
        assert!(sdp.contains("a=rtpmap:111 opus/48000/2\r\n"));
        assert!(sdp.contains("a=fmtp:111 minptime=10;useinbandfec=1\r\n"));
        assert!(sdp.contains("a=sendonly\r\n"));
    }

    #[test]
    fn video_section_declares_h264_and_rtx() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(sdp.contains("m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n"));
        assert!(sdp.contains("a=rtpmap:102 H264/90000\r\n"));
        assert!(sdp.contains("a=rtpmap:103 rtx/90000\r\n"));
        assert!(sdp.contains("a=fmtp:103 apt=102\r\n"));
        assert!(declares_rtx(&sdp));
    }

    /// answer 也必须带 RTX：只回 102 时网关认为我们不接受重传，
    /// 弱网下每个 FU-A 帧丢一个包就整帧作废（「文件只有几帧」）。
    #[test]
    fn remote_answer_declares_rtx() {
        let media = RemoteMedia {
            audio_ssrc: Some(20000),
            video_ssrc: Some(40000),
            cname: "abc".to_string(),
        };
        let sdp = build_remote_answer(&ice(), "AA", None, "0", "1", &media).unwrap();
        assert!(sdp.contains("m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n"));
        assert!(sdp.contains("a=rtpmap:103 rtx/90000\r\n"));
        assert!(sdp.contains("a=fmtp:103 apt=102\r\n"));
        assert!(declares_rtx(&sdp));
        // RTX 轨按标准不带 rtcp-fb。
        assert!(!sdp.contains("a=rtcp-fb:103"));
    }

    #[test]
    fn packetization_mode_one_is_mandatory() {
        // 缺 packetization-mode=1 则 FU-A 不可用，Agora 的 H264 帧超 MTU。
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(declares_fu_a(&sdp));
        assert!(sdp.contains("profile-level-id=42001f"));
        assert!(sdp.contains("level-asymmetry-allowed=1"));
    }

    #[test]
    fn rtcp_feedback_covers_documented_set() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        for fb in ["nack", "nack pli", "ccm fir", "goog-remb", "transport-cc"] {
            assert!(
                sdp.contains(&format!("a=rtcp-fb:102 {fb}\r\n")),
                "缺少 rtcp-fb {fb}"
            );
        }
    }

    #[test]
    fn ice_and_dtls_appear_in_both_sections() {
        let sdp = build_server_offer(&ice(), "AA:BB", Some("sha-256")).unwrap();
        assert_eq!(sdp.matches("a=ice-ufrag:ufrag1").count(), 2);
        assert_eq!(
            sdp.matches("a=ice-pwd:pwd-with-enough-length-24").count(),
            2
        );
        assert_eq!(sdp.matches("a=fingerprint:sha-256 AA:BB").count(), 2);
        assert_eq!(sdp.matches("a=setup:active").count(), 2);
        assert_eq!(sdp.matches("a=candidate:udpcandidate 1 udp").count(), 2);
    }

    #[test]
    fn rtcp_attribute_and_mux_are_both_present() {
        // 只写 `a=rtcp:` 会让 webrtc-rs 另起 RTCP 通道，gateway 只监听 mux 端口。
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert_eq!(sdp.matches("a=rtcp:9 IN IP4 0.0.0.0\r\n").count(), 2);
        assert_eq!(sdp.matches("a=rtcp-mux\r\n").count(), 2);
    }

    #[test]
    fn video_declares_transport_wide_cc() {
        // 不声明 extmap 就没有 transport-cc 反馈，网关会一直按最低码率推。
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(sdp.contains(&format!("a=extmap:4 {TWCC_EXT_URI}\r\n")));
        assert_eq!(sdp.matches("a=extmap:4").count(), 1);
    }

    #[test]
    fn candidate_line_matches_doc_shape() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(sdp.contains("a=candidate:udpcandidate 1 udp 2130706431 10.1.2.3 8443 typ host"));
    }

    #[test]
    fn default_fingerprint_algo_is_sha256() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        assert!(sdp.contains("a=fingerprint:sha-256 AA"));
    }

    #[test]
    fn missing_ice_is_rejected() {
        let bad = IceParameters::new("", "pwd");
        assert_eq!(
            build_server_offer(&bad, "AA", None).unwrap_err().code(),
            "agora.sdp_missing_ice"
        );
    }

    #[test]
    fn missing_fingerprint_is_rejected() {
        assert_eq!(
            build_server_offer(&ice(), "  ", None).unwrap_err().code(),
            "agora.sdp_missing_fingerprint"
        );
    }

    #[test]
    fn missing_candidate_is_rejected() {
        // 没 candidate 的 offer 发出去 gateway 不回 answer，表现为「一直没流」。
        let no_cand = IceParameters::new("u", "p");
        assert_eq!(
            build_server_offer(&no_cand, "AA", None).unwrap_err().code(),
            "agora.sdp_missing_candidate"
        );
    }

    #[test]
    fn media_sections_are_extractable() {
        let sdp = build_server_offer(&ice(), "AA", None).unwrap();
        let secs = media_sections(&sdp);
        assert_eq!(secs.len(), 2);
        assert_eq!(secs[0].kind, "audio");
        assert_eq!(secs[0].payload_types, vec![111]);
        assert_eq!(secs[1].kind, "video");
        assert_eq!(secs[1].payload_types, vec![102, 103]);
    }

    #[test]
    fn ice_parameters_completeness() {
        assert!(ice().is_complete());
        assert!(!IceParameters::new("", "x").is_complete());
        assert!(!IceParameters::new("x", "").is_complete());
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(SdpError::MissingIce.code(), "agora.sdp_missing_ice");
        assert_eq!(
            SdpError::MissingCandidate.code(),
            "agora.sdp_missing_candidate"
        );
    }
}
