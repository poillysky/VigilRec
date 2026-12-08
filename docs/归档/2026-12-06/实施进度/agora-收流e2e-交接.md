# Agora 收流 e2e 交接文档

> 日期：2026-12-05　范围：半糖（baoyu plat 449）Agora 观众录制链路「签名 → AP 选路 → join_v3 → WebRTC 收流」。
> 参考实现：`refs/girlcams/app/internal/agora/`（Go + Pion，只读参考，不进构建）。

## 1. 当前结论

**链路已全部打通**：签名 ✔ → AP 选路 ✔ → join_v3 ✔ → `on_add_video/audio_stream` ✔ → `subscribe`/`switch_video_stream` ✔ → ICE ✔ → DTLS ✔ → **RTP 收流 ✔ → 视频/音频 track ✔ → mp4 成品 ✔**。

最终 e2e（2026-12-05，`/tmp/e2e_ok.log`）：

```
[e2e] track kind=true  ssrcs=[40000]
[e2e] track kind=false ssrcs=[20000]
OK output=.../e2e_20261205_134558_p1.mp4 video=4100744B audio=278105B frames=366 wall=24.3s
```

## 2. 本轮已修复（含证据）

### 2.1 DTLS `bad certificate`（已修复）

- 现象：`on_p2p_lost` 带 `error_str":"error:14102412:SSL routines:dtls1_read_bytes:sslv3 alert bad certificate"`，PC `Disconnected`。
- 定位：开 `rtc-dtls` 日志后看到 `flight4 ... err:Some(ErrKeySignatureMismatch)`。根因是 `rtc-dtls` 默认拒绝「短 RSA 签名」（`rtc-dtls-0.21.2/src/crypto/mod.rs:299-304`），而 Agora 网关 DTLS 客户端证书用的正是短 RSA 签名；Pion/Go 走 `crypto/rsa` 默认接受。
- 修复：`crates/capture/src/agora_session.rs` 的 `build_answerer` 里构造 `SettingEngineBuilder::new().with_allow_insecure_verification_algorithm(true).build()` 并 `with_setting_engine(...)`。
- 结果：Flight 4/6 通过、`pc state = Connected`、收到 `on_p2p_ok`。该开关是 rtc-dtls 对 Go/Pion 行为的等价对齐。

### 2.2 `subscribe` 报文与 Go 逐字对齐（已修复）

Go 实现 `pionrec.go:589-608`：

```json
{"_id":"<randHex(3)>","_type":"subscribe","_message":{
  "stream_id":<uid>,"stream_type":"video|audio","mode":"live","codec":"h264",
  "p2p_id":1,"twcc":false,"rtx":false,"extend":"","ssrcId":<ssrcId>}}
```

此前的两个偏差：
1. `stream_type` 用了数字 `0/1`（Go 是字符串 `"video"`/`"audio"`）；
2. `stream_id` 取自报文里的 `stream_id` 字段，但真实 `on_add_*` 报文没有该字段 → 一直发 `0`；Go 用的是 `_message.uid`。

已改：
- `crates/agora/src/signal.rs`：`SubscribeRequest` 改为字符串 `stream_type`，补齐 `_id`/`p2p_id`/`twcc`/`rtx`/`extend`；`switch_video_json` 补 `_id`；`parse_signal` 的 `AddVideo/AddAudio` 在缺 `stream_id` 时回退为 `uid`。
- 文档同步：`docs/2-分层设计/11-媒体面.md` 的 subscribe 字段说明（先改文档后改代码）。
- 单测：`cargo test -q -p vigilrec-agora` 全过。

### 2.3 协商方向改为「本地 offerer / 网关 answer」（已修复）

- 依据：Agora Web SDK 4.20.0（`refs/girlcams/app/internal/agora/websdk/assets/AgoraRTC_N-4.20.0.js`）的 `REQUEST_P2P_CONNECTION_PARAMS`：客户端先用 recvonly 收发器 `createOffer`，把 offer 的 ICE/DTLS 参数写进 join_v3；`JOIN_RESPONSE` 后把网关 ortc 合成为 answer，再 `setLocalDescription(offer)` / `setRemoteDescription(answer)`。
- 旧实现方向相反（网关 ortc 当 offer、本地当 answerer），网关拿不到本地真实 ICE 凭据与 DTLS 指纹。表现为：ICE 连通、DTLS 完成、subscribe ack 成功，但网关不推流。
- 已改（`crates/capture/src/agora_session.rs` + `crates/agora/src/ortc.rs` + `sdp.rs`）：
  - `build_offerer`：注册 opus pt111 / H264 pt102，加 audio/video `Recvonly` 收发器 → `createOffer` → `setLocalDescription`。
  - `local_ortc(ufrag, pwd, fingerprint, algo)`：join 的 `ortc.iceParameters` 与 `dtlsParameters.fingerprints` 改用本地 offer 的真实值（`rtpCapabilities` 仍用模板）。
  - `apply_remote_answer`：用网关 ortc 合成 answer（mid 取自本地 offer 的 `a=mid:`，方向 `sendonly`）后 `setRemoteDescription(answer)`。
- 证据：`ErrMismatchUsername` 计数从多次降为 **0**，网关 binding request 全部被应答。

### 2.4 answer 补 `a=ssrc`（已修复，收流最后一环）

- 现象：方向修正后传输层已持续有字节（约 200 pkts/s、180 KB/s），但 `on_track` 仍不触发。
- 定位：`rtc-0.21.2/src/peer_connection/handler/endpoint.rs` 的 `find_track_id` 只按 receiver track 的 **SSRC** 匹配；`sdp/mod.rs` 的入站轨解析只认 SDP 的 `a=ssrc:`。answer 里没有 `a=ssrc` 时所有 RTP 走 `drop rtp packet ssrc = N` 分支（该日志只在 debug 级别，之前被淹没）。
- 已改：join 后先 `collect_initial_adds` 收 `on_add_*` 的 `ssrcId`/`cname`，再调 `sdp::build_remote_answer(..., &RemoteMedia{audio_ssrc, video_ssrc, cname})` 写 `a=ssrc:<ssrc> cname:...`；随后补发 subscribe。
- 证据：`[e2e] track kind=true ssrcs=[40000]`、`[e2e] track kind=false ssrcs=[20000]`，落盘 4.1 MB H264 + 278 KB Opus。

### 2.5 裸流收尾输出名（已修复）

- `single_output_name` 不认 `.h264`/`.h265` 分片名，输出与输入同名，ffmpeg 报 `Output ... same as Input #0 - exiting`。
- 已改：`crates/agora/src/finalize.rs` 对裸流后缀统一换成 `.mp4`，并补单测。

## 3. 历史疑点复盘（已全部解释）

- `ErrMismatchUsername expected(AQO...:gq5o) actual(nuoy:gq5o)`：网关用 join 声明的 ufrag 发 binding request，而旧 answerer 的 PC 又随机了一套。2.3 的本地 offerer 方案让两者天然一致。
- 「subscribe 无 ack」：不是协议要求；本地收到的是 `{"_id":"","_result":"success"}` 形式的 ack。真正不推流的原因是 2.3/2.4。
- 「Go 是否也会 mismatch」：Go `pionrec.go` 同样用随机 ufrag 拼 join，方向也是 answerer，按本次实测结论，这条旧路线在 webrtc-rs 上不成立；以 Web SDK 的 offerer 流程为准。

## 4. 临时调试代码（已清理）

2026-12-05 已清理完毕：

- `crates/capture/src/agora_session.rs`：全部 `[e2e]` stderr 打印已改为 `tracing`（`debug!` 记录报文/ICE/edge 细节，`info!` 记录 AP 选路与远端轨道）；`/tmp/agora_join_response.json`、`/tmp/agora_*.sdp` 落盘、5s transport stats 采样已删除。
- `crates/capture/examples/agora_e2e.rs`：保留（唯一的真实链路回归入口），删除 `DtlsLogger` 与 `log::set_logger`。
- `crates/capture/Cargo.toml`：删除 `[dev-dependencies] log = "0.4"`。
- `grep -rn "\[e2e\]\|dbg!" crates/` 已无命中；`/tmp` 命中均为单测固定路径。

## 5. 关键文件与位置

| 位置 | 说明 |
| --- | --- |
| `crates/agora/src/signal.rs` | join/AP/subscribe/switch 报文构造与解析；`rand_str`、`rand_hex`、`host_uid_from_channel` |
| `crates/agora/src/sdp.rs` | `build_remote_answer`（本地 offerer 的 answer 合成，含 `a=ssrc`）、`local_ice_credentials`/`local_dtls_fingerprint`/`media_mids` |
| `crates/agora/src/ortc.rs` | `local_ortc(ufrag, pwd, fingerprint, algo)`：模板 + 本地 offer 的真实 ICE/DTLS |
| `crates/capture/src/agora_session.rs` | AP 选路、join、`build_offerer`、`collect_initial_adds`、`apply_remote_answer`、订阅、收流循环；`FIRST_FRAME_TIMEOUT_SECS = 15` |
| `crates/capture/examples/agora_e2e.rs` | 临时 e2e（复用 token 缓存，不重签） |
| `crates/agora/src/ortc_template.json` | join 用 ortc 模板（`rtpCapabilities` 底座；ICE/指纹由本地 offer 覆盖） |
| `crates/agora/src/finalize.rs` | `single_output_name`：`.h264`/`.h265` 分片换 `.mp4` |
| `refs/girlcams/app/internal/agora/websdk/assets/AgoraRTC_N-4.20.0.js` | **协议 ground truth**：`REQUEST_P2P_CONNECTION_PARAMS`、`JOIN_RESPONSE` → `connect()`（offerer + 合成 answer） |
| `refs/girlcams/app/internal/agora/pionrec.go` | 旧 Go 路线（answerer）参考：`joinAttempt` L388-470、`recvLoop` L536-614、`startPion` L617-807 |
| `docs/2-分层设计/11-媒体面.md` | §6.5.2/6.5.3 已按 offerer 方向改写，含 `a=ssrc` 约束 |

## 6. 速度问题（已确认）

- e2e **复用签名**：直接读 `data/agora_token.json` 里 `expire` 最大的一条，不重新签名。
- 慢的两个来源：`FIRST_FRAME_TIMEOUT_SECS = 15`（`agora_session.rs:86`）+ 开跑前 2 轮 AP 探测（4 域名 × 8s）。e2e 的 cancel 已压到 25s。

## 7. 收尾清单

1. ~~解决 RTP 收流~~（已完成，见 §2.3/§2.4）。
2. ~~删除 §4 全部临时代码与 dev-dependency~~（已完成，`agora_e2e.rs` 保留作为回归入口）。
3. 自检：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
4. 回填 `docs/实施进度/设计对齐记录.md`。
