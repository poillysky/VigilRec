# rtc 0.21.2 私有补丁

上游 `rtc` 只允许在 SDP 已声明的 `a=ssrc` 上绑定入站 RTP；多 `m=` 段（BUNDLE）
场景下，`bind_undeclared_ssrc` 直接返回 `false`，新 SSRC 的 RTP 会被
`drop rtp packet ssrc = N` 丢弃。

Agora 网关在以下场景会给**已建立的同一条连接**下发新 SSRC（协商期已固定，
无法通过信令重新写 SDP）：

- 主播重推流 / 换轨：视频 40000 → 40002、音频 20000 → 20002；
- 进房时主播音频处于 muted（无 `on_add_audio_stream`），解除静音后音频包
  带真实 SSRC 到达。

未打补丁时只能整条连接重进房（重新 AP 选路 + join + DTLS + answer），既产生
多余分片/换轨，又会在主播静音态丢掉整场音轨。

## 补丁内容

`src/peer_connection/handler/interceptor.rs`

- 新增 `bind_undeclared_ssrc_multi`：`rtp_transceivers.len() != 1` 时不再直接
  返回 `false`，而是按入站 RTP 的 payload type 找到协商了该 codec 的接收
  transceiver（Opus 111 只属于音频、H264 102 只属于视频，RTX/FEC 等修复
  codec 跳过），把新 SSRC 追加绑定到该 transceiver 的已有 receiver track：
  - 追加 coding 到 track codings 与 receiver coding parameters；
  - 绑定拦截器流（NACK/RTX/TWCC 统计）；
  - 创建 inbound RTP stats 并 `emit_on_open`（同一 `track_id` 已打开时
    webrtc-rs 只补 coding、不会重复触发 `on_track`）。
- 若该 m= 段原本没有任何 `a=ssrc`（轨道 codings 为空），则按正确 `kind` 新建
  receiver track，避免落到默认的 Unspecified 占位轨。

升级 `rtc` / `webrtc` 时需重新移植该函数（搜索 `[VigilRec patch]`）。
