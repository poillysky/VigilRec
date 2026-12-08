# 可观测性与 Grafana 大盘

> 定位：把「房间/录制/磁盘/网络」运行态暴露为 **Prometheus 指标**（可选 exporter 端点）+ 一套**开箱 Grafana 面板**，供告警与排障。
> 关系：事件/告警的业务口径见 `4-运维/20-执行与运维.md` §2/§3 与 `2-分层设计/18-通知与告警分发.md`；本文只管**指标数值面**与**大盘可视化**。
> 参考：`refs/bililive-go/src/metrics/metrics.go`（自定义 Collector 范式）、`refs/bililive-go/docs/grafana.md` + `refs/bililive-go/contrib/grafana`（面板 JSON）、`refs/bililive-go/contrib/prometheus`（prometheus.yml）。

---

## 1. 两条观测面并存

| 面 | 用途 | 形态 |
|---|---|---|
| **A. 内建 HTTP/SSE**（默认，零依赖） | 本应用前端/轻量脚本消费 | `/api/system`、`/api/stats`、`/api/events`(SSE)，见 20-执行与运维 §1 |
| **B. Prometheus 指标**（可选开启） | 接入 Grafana、长期趋势、跨实例聚合 | `GET /metrics`（Prometheus text format），需 `observe.prometheus=true` |

A 永远是基线；B 是接专业监控栈时才启。两者数据源相同（都读运行态快照），口径必须一致。

---

## 2. Prometheus 指标定义

> 命名前缀 `vigilrec_`（对齐 bililive 的 `bgo_` 前缀做法：`bgo_live_status`/`bgo_live_duration_seconds`/`bgo_recorder_total_bytes`）。

### 2.1 指标清单

| 指标 | 类型 | 标签 | 说明 |
|---|---|---|---|
| `vigilrec_up` | gauge | — | 进程存活（恒 1，靠抓取判断） |
| `vigilrec_build_info` | gauge | `version`,`api_version` | 版本信息（恒 1） |
| `vigilrec_room_state` | gauge | `room`,`platform` | 房间状态编码（0=idle..7=paused，编码表见 §2.2） |
| `vigilrec_room_live` | gauge | `room`,`platform` | 是否开播（1/0） |
| `vigilrec_rooms_total` | gauge | `state` | 各状态房间数（聚合） |
| `vigilrec_rooms_recording` | gauge | — | 正在录制房间数 |
| `vigilrec_recorder_bytes_total` | counter | `room`,`platform`,`protocol` | 累计写入字节（对齐 `bgo_recorder_total_bytes`） |
| `vigilrec_recorder_duration_seconds` | counter | `room`,`platform` | 累计录制时长（对齐 `bgo_live_duration_seconds`） |
| `vigilrec_recorder_segments_total` | counter | `room`,`platform` | 累计分片数 |
| `vigilrec_recorder_gaps_total` | counter | `room`,`platform` | 累计缺口分片（永久失败/窗口滑过），>0 且增长=产物有空洞 |
| `vigilrec_session_active` | gauge | `protocol` | 活跃会话数 |
| `vigilrec_ffmpeg_fallback_total` | counter | `reason` | ffmpeg 兜底触发次数（红线：应 ≈0，异常上升告警） |
| `vigilrec_network_retry_total` | counter | `kind` | 重试次数（按错误类） |
| `vigilrec_disk_free_bytes` | gauge | `path` | 各盘可用字节 |
| `vigilrec_disk_used_ratio` | gauge | `path` | 使用率 0..1 |
| `vigilrec_errors_total` | counter | `room`,`code` | 按错误码累计（`NET_TIMEOUT`/`AUTH_EXPIRED`…见附录） |
| `vigilrec_notify_sent_total` | counter | `channel`,`ok` | 通知发送次数（成功/失败） |
| `vigilrec_post_completed_total` | counter | — | 后处理任务完成数 |
| `vigilrec_post_failed_total` | counter | — | 后处理任务失败数 |
| `vigilrec_uptime_seconds` | counter | — | 进程运行时长 |

> 共 20 条。`post_*` 两条与 `/api/stats` 的 `post{completed,failed}` 同源（都取 `PipelineMetrics`），
> 面板上「后处理成功率」直接用 `rate(post_completed) / (rate(post_completed)+rate(post_failed))`，
> 不要在前端另算一套。

### 2.2 room_state 编码表（gauge 数值语义）

| 值 | 状态 |
|---|---|
| 0 | Idle |
| 1 | Probing |
| 2 | Resolving |
| 3 | Starting |
| 4 | Recording |
| 5 | Finalizing |
| 6 | Backoff |
| 7 | Paused |

> 与 `02-架构总览与领域模型.md` §3.2 typestate 顺序一致；新增状态必须追加到末尾并同步本文与 02。

### 2.3 实现方式（Rust）

- 不做常驻后台采集线程：**抓取时实时读运行态快照**（对齐 bililive 的自定义 `Collector.Collect` 模式——拉起时现算，而非维护独立 gauge 生命周期）。
- 落点：`crates/httpd`（`/metrics` 路由 + `observe_bridge` 折快照）+ `crates/observe`（纯编码：`prometheus.rs` 渲染文本、`api.rs` 出 JSON、`snapshot.rs` 定数据形状、`room_state.rs` 定编码表）。
- **不用 `prometheus` crate**：它要求先注册 metric family 再逐个 `Collect`，而我们的指标全部由一次快照现算，注册表反而要多维护一份「名字 → 类型 → 帮助文本」的副本，两份必然漂移。`observe` 手写文本格式（一行 `# HELP`、一行 `# TYPE`、若干样本），全套可脱离运行时纯函数单测。
- `vigilrec_room_state`/`recorder_*` 标签 `room` 用稳定 `Room.id` 前 8 位，避免高基数；`platform` 用平台 id。截断后**必须去重**（重名追加 `-2`/`-3`）：两个房间 id 前 8 位相同时，Prometheus 会因为重复 label 组合拒绝整个指标族，表现为「加了个房间，监控全黑」。
- **两条观测面同源**：`/metrics`、`/api/system`、`/api/stats` 都由同一个 `observe_bridge::build_snapshot` 折出的快照渲染，因此不可能出现「Grafana 说 3 路在录、前端说 2 路」。

---

## 3. 抓取配置（prometheus.yml）

```yaml
# 参考 refs/bililive-go/contrib/prometheus/prometheus.yml 范式
scrape_configs:
  - job_name: vigilrec
    scrape_interval: 30s
    scrape_timeout: 10s
    static_configs:
      - targets: ["127.0.0.1:PORT"]   # 本机 httpd 端口
    metrics_path: /metrics
```

多实例：`targets` 列多个 `host:port`，标签 `instance` 自动区分。

---

## 4. Grafana 大盘设计

> 面板 JSON 落 `contrib/grafana/vigilrec-dashboard.json`（对齐 bililive `contrib/grafana` 的目录习惯）。
>
> 已随仓库提交，25 个数据 panel + 6 个 row 分区，uid `vigilrec-overview`，导入后选数据源即可用。
> 导入方式：Grafana → Dashboards → Import → 上传该 JSON → 选 `DS_PROMETHEUS` 对应的 Prometheus 数据源。
> 大盘与 §2.1 的 20 条指标是**双向绑定**的：新增指标必须同时补进大盘，否则面板上看不见；删除指标同理。

### 4.1 面板分区

| 行 | 面板 | 查询要点 |
|---|---|---|
| **概览** | 存活/版本、进程 uptime、房间总数 & 按状态饼图 | `vigilrec_up`,`sum by(state)(vigilrec_rooms_total)` |
| **房间状态** | 当前录制房间数、各状态时间序列、每房间 state 编码热力/表 | `vigilrec_rooms_recording`,`vigilrec_room_state` |
| **录制吞吐** | 累计字节速率（`rate(bytes_total[5m])`）、分片速率、活跃会话数 | `rate(vigilrec_recorder_bytes_total[5m])` |
| **质量** | **缺口增长**（`rate(gaps_total[5m])>0` 高亮）、**ffmpeg 兜底速率**（应≈0）、错误码速率 | `rate(vigilrec_recorder_gaps_total[5m])`,`rate(vigilrec_ffmpeg_fallback_total[5m])`,`rate(vigilrec_errors_total[5m])` |
| **磁盘** | 各盘可用/使用率、低水位标线 | `vigilrec_disk_free_bytes`,`vigilrec_disk_used_ratio` |
| **网络/通知** | 重试速率、通知成功/失败速率 | `rate(vigilrec_network_retry_total[5m])`,`rate(vigilrec_notify_sent_total[5m])` |

### 4.2 关键告警规则（Prometheus alerting / Grafana alert）

```yaml
groups:
  - name: vigilrec
    rules:
      - alert: RecordingGapsGrowing
        expr: rate(vigilrec_recorder_gaps_total[5m]) > 0
        for: 5m
        labels: {severity: warning}
        annotations: {summary: "房间 {{$labels.room}} 持续产生缺口，产物有空洞"}
      - alert: FfmpegFallbackSpike
        expr: rate(vigilrec_ffmpeg_fallback_total[5m]) > 0.05
        for: 10m
        labels: {severity: warning}
        annotations: {summary: "ffmpeg 兜底异常上升（红线：应为0，查自研路径）"}
      - alert: DiskLow
        expr: vigilrec_disk_used_ratio > 0.9
        for: 5m
        labels: {severity: critical}
        annotations: {summary: "磁盘 {{$labels.path}} 使用率 >90%"}
      - alert: RoomStuckRecording
        expr: (vigilrec_room_state == 4) and (rate(vigilrec_recorder_bytes_total[10m]) == 0)
        for: 10m
        labels: {severity: warning}
        annotations: {summary: "房间 {{$labels.room}} 处于录制态但 10 分钟零字节（卡流）"}
      - alert: ProcessDown
        expr: absent(vigilrec_up) or vigilrec_up == 0
        for: 2m
        labels: {severity: critical}
```

> **质量红线优先**：`RecordingGapsGrowing`、`FfmpegFallbackSpike` 两条对应 20-执行与运维 §2 的「产物有空洞」「ffmpeg 兜底计数告警」，是录制完整性的命门，优先于吞吐类面板。

---

## 5. 面板与事件面的对应

| Grafana 看到 | 对应 SSE 事件/告警键（20 运维 §3） |
|---|---|
| `vigilrec_disk_used_ratio` 高 | `disk_low` → 通知 |
| `vigilrec_errors_total{code=AUTH_EXPIRED}` 上升 | `cookie_invalid` |
| `vigilrec_errors_total{code=SEG_INVALID}` + gaps | `permanent_error` / 产物空洞 |
| `vigilrec_room_state=6` 持续 | `room_backoff` |
| `vigilrec_notify_sent_total{ok=false}` | 通知渠道故障（查渠道配置） |

指标是「趋势」，事件是「时点」；排障时先看指标定位哪类，再翻 `/api/events/history` 看具体事件。

---

## 6. 配置项

```yaml
observe:
  prometheus: true          # 开启 /metrics 端点（默认 false）
  metrics_path: /metrics
  room_label_len: 8         # room 标签用 Room.id 前 N 位，控基数
```

- 关闭时 `/metrics` 返回 404，不影响内建 HTTP/SSE。
  **刻意不用 403**：403 会让 Prometheus 把目标标成 `up=0` 并触发 `ProcessDown`，而这里只是没开这个功能。
- `metrics_path` 必须**以 `/` 开头**；填成 `/healthz`、`/readyz` 或 `/api/*` 时回退 `/metrics`——占用探针路径会让编排层拿不到 `status: ok` 从而反复重启进程，错在配置里而不在进程里。
- 路径在**请求时**按当前配置匹配（`static_handler` 动态判定），设置页改完下一次抓取即生效，无需重启。
- 单机自用可只开内建面；接 Grafana/Prometheus/告警栈才开 B 面。

---

## 7. 验收门禁

1. `observe.prometheus=true` 后 `curl /metrics` 返回合法 Prometheus text，含 `vigilrec_up 1` 与各房间 `vigilrec_room_state`。
2. 录制一个房间 → `vigilrec_recorder_bytes_total` 单调增长；停录后停增。
3. 人为制造缺口（断流超重试）→ `vigilrec_recorder_gaps_total` 增长，Grafana `RecordingGapsGrowing` 触发。
4. 灌满磁盘 → `vigilrec_disk_used_ratio` 上升并触发 `DiskLow`。
5. 导入 `contrib/grafana/vigilrec-dashboard.json` → 各面板有数据、无 `No data`（除真无流量）。

---

*指标标签基数必须受控（room 用短 id、platform 用 id）；新增指标先在此登记再落 `crates/observe`。大盘 JSON 与本文同源维护。*
