//! 本地 ortc 模板（`11§6.5.2` join_v3 的 `ortc` 与 `attributes` 两个字段）。
//!
//! 模板来自 `refs/girlcams/app/internal/agora/templates/ortc_template.json`
//! （7.1 KB，纯数据）。为什么必须原样内嵌而不是「按需构造」：
//!
//! 1. **`rtpCapabilities.sendrecv` 是网关侧的协商白名单**。我们只声明 opus +
//!    H264 两项也能跑通，但网关会按「客户端能力」决定推哪一档——少声明 VP9/AV1
//!    会让它在 VP9 房间直接拒绝（`on_user_banned` 之前先报能力不匹配）。
//! 2. **`recv.videoCodecs` 里的三档（VP9 pt35 / VP9 pt37 / AV1 pt47）不是装饰**：
//!    服务端 offer 的 `m=video` 只给 H264 pt102/103，但 join 阶段网关要靠这份
//!    列表判断「这个客户端能接哪些转码档」，缺了会被当成老 SDK 降级到 240p。
//! 3. **`attributes.userAttributes.maxSubscription=50` 与
//!    `enablePublishedUserList=true` 决定 `on_add_video_stream` 会不会下发**。
//!    把 `enablePublishedUserList` 关掉，网关就不再推送「有人上麦」事件，
//!    表现是「频道里有流但我们一直收到 0 个 `on_add_*`」。
//!
//! ## 唯一必须每次覆盖的字段
//!
//! `iceParameters` 必须每次 join 重新生成（`pionrec.go:420-421`）：模板里的
//! `wJsS`/`j1fG7IgWC5050HzqeGf3Zosf` 是参考实现的固定值，直接照抄会让网关把
//! 每次重连当成同一个 ICE 会话、复用旧候选，重连后收不到任何流。
//!
//! ## 必须由调用方注入的三个字段（标准 offerer 流程）
//!
//! Agora Web SDK 的 join_v3 里 `ortc` 不是模板常量，而是**本地 PeerConnection 的真实
//! 参数**：`REQUEST_P2P_CONNECTION_PARAMS` 先用 recvonly 收发器 `createOffer`，
//! 再把 offer 里的 `ice-ufrag/ice-pwd`、DTLS 指纹与 rtpCapabilities 填进 join。
//! 网关据此才知道往哪里发媒体（实测网关的 STUN binding request 用户名就是
//! `<join ufrag>:<gateway ufrag>`）；模板里的随机值只会让媒体永远不来。
//!
//! 所以 [`local_ortc`] 必须接收本地 offer 的 ICE 凭据与 DTLS 指纹并覆盖模板。

use crate::signal::SignalError;

/// 内嵌的 ortc 模板（原样来自参考实现）。
const TEMPLATE: &str = include_str!("ortc_template.json");

/// 构造 join 用的本地 `ortc`（用本地 offer 的真实 ICE 凭据与 DTLS 指纹覆盖模板）。
///
/// # Errors
///
/// 模板被改坏（不是合法 JSON 或结构变了）时报 [`SignalError::ApBadJson`]。
/// 这是编译期内嵌的常量，运行时几乎不可能失败；用 `Result` 是为了让调用方
/// 不必 `unwrap`（workspace 里 `clippy::unwrap_used` 是 warn）。
pub fn local_ortc(
    ufrag: &str,
    pwd: &str,
    fingerprint: &str,
    algo: &str,
) -> Result<String, SignalError> {
    let mut root: serde_json::Value = serde_json::from_str(TEMPLATE)
        .map_err(|e| SignalError::ApBadJson(format!("ortc 模板不是合法 JSON：{e}")))?;
    let ortc = root
        .get_mut("ortc")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| SignalError::ApBadJson("ortc 模板缺 ortc".to_string()))?;
    let ice = ortc
        .get_mut("iceParameters")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| SignalError::ApBadJson("ortc 模板缺 ortc.iceParameters".to_string()))?;
    ice.insert(
        "iceUfrag".to_string(),
        serde_json::Value::String(ufrag.to_string()),
    );
    ice.insert(
        "icePwd".to_string(),
        serde_json::Value::String(pwd.to_string()),
    );
    let dtls = ortc
        .get_mut("dtlsParameters")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| SignalError::ApBadJson("ortc 模板缺 ortc.dtlsParameters".to_string()))?;
    dtls.insert(
        "fingerprints".to_string(),
        serde_json::json!([{ "hashFunction": algo, "fingerprint": fingerprint }]),
    );
    serde_json::to_string(ortc).map_err(|e| SignalError::ApBadJson(format!("ortc 序列化失败：{e}")))
}

/// 构造 join 用的 `attributes` JSON（模板里的 `userAttributes` 原样取）。
///
/// # Errors
///
/// 同 [`local_ortc`]。
pub fn attributes_json() -> Result<String, SignalError> {
    let root: serde_json::Value = serde_json::from_str(TEMPLATE)
        .map_err(|e| SignalError::ApBadJson(format!("ortc 模板不是合法 JSON：{e}")))?;
    let attrs = root
        .get("attributes")
        .ok_or_else(|| SignalError::ApBadJson("ortc 模板缺 attributes".to_string()))?;
    serde_json::to_string(attrs)
        .map_err(|e| SignalError::ApBadJson(format!("attributes 序列化失败：{e}")))
}

/// 模板里声明的 recv 视频编解码器数（自检用）。
///
/// 网关侧只推 H264，所以这个值只用于「模板有没有被截断」的自检——
/// 参考实现的模板是 3（VP9 pt35 / VP9 pt37 / AV1 pt47）。
#[must_use]
pub fn recv_video_codec_count() -> usize {
    serde_json::from_str::<serde_json::Value>(TEMPLATE)
        .ok()
        .and_then(|v| {
            v.get("ortc")?
                .get("rtpCapabilities")?
                .get("recv")?
                .get("videoCodecs")?
                .as_array()
                .map(Vec::len)
        })
        .unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_and_has_expected_shape() {
        let root: serde_json::Value = serde_json::from_str(TEMPLATE).unwrap();
        assert!(root.get("ortc").is_some());
        assert!(root.get("attributes").is_some());
        // recv 必须保持 Web SDK 4.20.0 原样：三档 VP9/VP9/AV1，audio/video 扩展为空。
        // 抓包实测（rec_capture2.json）Web SDK 就是用这份声明收 H264 流的，
        // 改成 H264 反而偏离参考实现。
        let recv = &root["ortc"]["rtpCapabilities"]["recv"];
        let names: Vec<&str> = recv["videoCodecs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["rtpMap"]["encodingName"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["VP9", "VP9", "AV1"],
            "recv 视频档位被改动: {names:?}"
        );
        assert_eq!(
            recv["audioCodecs"].as_array().unwrap().len(),
            0,
            "recv 音频档位被改动"
        );
        // H264/opus 在 sendrecv 里（网关据此决定推哪一档）。
        let sendrecv = &root["ortc"]["rtpCapabilities"]["sendrecv"];
        let sc_names: Vec<&str> = sendrecv["videoCodecs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["rtpMap"]["encodingName"].as_str().unwrap())
            .collect();
        assert!(
            sc_names.contains(&"H264"),
            "sendrecv 缺少 H264: {sc_names:?}"
        );
        let sc_audio: Vec<&str> = sendrecv["audioCodecs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["rtpMap"]["encodingName"].as_str().unwrap())
            .collect();
        assert!(
            sc_audio.contains(&"opus"),
            "sendrecv 缺少 opus: {sc_audio:?}"
        );
    }

    #[test]
    fn local_ortc_uses_supplied_ice_and_fingerprint() {
        let json = local_ortc("ufrag", "pwd", "AA:BB", "sha-256").unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["iceParameters"]["iceUfrag"], "ufrag");
        assert_eq!(v["iceParameters"]["icePwd"], "pwd");
        assert_eq!(
            v["dtlsParameters"]["fingerprints"][0]["hashFunction"],
            "sha-256"
        );
        assert_eq!(
            v["dtlsParameters"]["fingerprints"][0]["fingerprint"],
            "AA:BB"
        );
    }

    #[test]
    fn local_ortc_keeps_capabilities() {
        // 指纹是网关用来校验 DTLS 握手的，真实握手用本地 offer 的指纹；
        // rtpCapabilities 模板原样保留（网关按它决定下发的编码档位）。
        let v: serde_json::Value =
            serde_json::from_str(&local_ortc("u", "p", "AA", "sha-256").unwrap()).unwrap();
        assert_eq!(
            v["rtpCapabilities"]["sendrecv"]["audioCodecs"]
                .as_array()
                .unwrap()
                .len(),
            8
        );
        assert_eq!(
            v["rtpCapabilities"]["sendrecv"]["videoCodecs"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        // 模板里的 version 是字符串 `"2"`（参考实现原样），不是数字。
        assert_eq!(v["version"], serde_json::json!("2"));
    }

    #[test]
    fn attributes_carry_subscription_settings() {
        let v: serde_json::Value = serde_json::from_str(&attributes_json().unwrap()).unwrap();
        let ua = &v["userAttributes"];
        assert_eq!(ua["maxSubscription"], 50);
        assert_eq!(ua["enablePublishedUserList"], true);
    }
}
