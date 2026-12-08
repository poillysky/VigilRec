# 数据模型与 API 契约

> 定位：前后端之间的**唯一事实契约**——核心数据模型（`Room`/`Session`/`Segment`/`Artifact`/`Task`）的字段定义 + REST API 端点 + SSE 事件协议 + WebSocket 契约 + 兼容性/版本规则。
> 关系：领域模型概念见 `1-架构/02-架构总览与领域模型.md` §3；端点实现见 `2-分层设计/16-L7接入层.md` §12；配置字段见 `4-运维/20-执行与运维.md` §1。**本表是三者对上/对外的稳定接口面**，实现先照此定类型，再落代码。
> 参考：`refs/bililive-go/docs/API.md`（lives/info/config 端点范式）。

---

## 1. 契约总原则

1. **前端不硬编码平台/房间列表**：所有平台能力、房间清单均来自后端；前端只渲染 API 给的数据（红线第 1、7 条）。
2. **写操作一律走 API 并等后端确认**：无直连 DB、无乐观绕过。
3. **快照 + 增量**：`app_state` 四份 JSON（rooms/platforms/settings/events）既是初始快照也是 SSE 首帧全量；后续增量带 `version`（帧号），前端按帧号合并防旧覆盖。载荷内的 `config_version` 是乐观锁号，与帧号分开。
4. **版本化**：API 路径带 `/api/`；破坏性变更升 `api_version`（`GET /api/info` 暴露），前端按版本特性开关。
5. **凭据脱敏**：任何**批量**响应返回的 token/cookie/密码/密钥均为掩码（`***`），真实值只在服务端 config.yml。唯一的例外是 `POST /api/secret`：用户点某一只眼睛时单字段读一次明文，白名单见 §3.1 下方说明。
6. **统一错误体**：所有非 2xx 返回 `{ "error": { "code": "...", "message": "...", "detail": {...} } }`，`code` 取自附录错误码表。

---

## 2. 核心数据模型

### 2.1 Room（直播间，长期）

```rust
pub struct Room {
    pub id: String,                  // 稳定 hash（live_url 归一后哈希），见 §2.6
    pub live_url: String,            // 原始直播间 URL
    pub platform: String,            // 平台标识（小写，如 "douyin"/"bilibili"/"stripchat"）
    pub name: String,                // 显示名（用户可改，不参与 id 计算）
    pub profile: Option<String>,     // 域 Profile 名（见 07-L1.5域Profile层），可选
    pub enabled: bool,               // 是否参与定时探测
    pub important: bool,             // 重要房间：配额紧张时优先、淘汰时最后
    // —— 运行态（只读派生，非持久配置）——
    pub runtime: RoomRuntime,
}

pub struct RoomRuntime {
    pub state: RoomState,            // Idle/Probing/Resolving/Starting/Recording/Finalizing/Backoff/Paused
    pub live_status: LiveStatus,     // Public/Private/Offline/NotFound/RateLimited/...
    pub host_name: String,
    pub room_name: String,
    pub stream_plan: Option<StreamPlanTag>, // 当前取流方案摘要（protocol/format/quality）
    pub current_session: Option<u64>,       // 当前 Session id（u64）
    pub last_error: Option<ErrorBrief>,     // 最近一次错误（code/message/ts）
    pub notify_enabled: bool,
    pub recorder: Option<RecorderProgress>, // 录制中实时进度（未录制为 None）
}

// 录制中实时进度：引擎按秒从写线程账本快照到运行态，SSE `rooms` 帧随之刷新。
// 前端「正在录制」显示 bytes、「已录制」显示 duration_ms，与参考实现同口径。
pub struct RecorderProgress {
    pub session_id: u64,
    pub bytes: u64,       // 本次会话已写字节
    pub segments: u64,    // 已落分片数
    pub gaps: u64,        // CDN 跳号丢片数
    pub duration_ms: u64, // 本次会话已录制时长（毫秒）
}
```

- `state` 枚举与 `02-架构总览与领域模型.md` §3.2 typestate 一一对应，对外以字符串序列化（首字母大写：`Idle`/`Probing`/`Resolving`/`Starting`/`Recording`/`Finalizing`/`Backoff`/`Paused`，与 `RoomRuntimeView` 实现一致）。
- `live_status` 取自 `05-L1平台适配层.md` `LiveStatus` 枚举。
- 运行态**不持久化**，重启后重建。
- 平台私有的额外配置（cookie jar 引用、番号、画质偏好等）不在 Room 上，统一放
  `platforms.<id>.extra`（见 §12.1 的 `PlatformConfig`），因为它是**按平台**而不是按房间；
  同一平台的所有房间共用一份凭据与偏好。

### 2.2 Session（一次连续录制）

缺口只落两个扁平计数，不落 `GapLedger` 结构体：账本的运行期字段（`covered_end`、
`max_seq_seen`、`seq_step`）是**推导状态**，重启后由索引文件重算，落库只会多一份会漂移的副本。
`lost_count` 这个名字在任何一处实现里都不存在，历史文档误写，此处更正。

```rust
pub struct Session {
    pub id: u64,                     // 状态库自增序列，对外渲染成字符串
    pub room_id: String,
    pub seq: u64,                    // 同房间内递增的会话序号
    pub run_id: u64,                 // 本次连续录制 run 的首片会话 id（== id 表示首片）
    pub part_no: u32,                // 分片号（1 起）
    pub protocol: String,            // hls/flv/direct/webrtc
    pub platform: String,
    pub host_name: String,           // 冗余存，收尾时不必回查 rooms
    pub profile: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub status: SessionStatus,       // Recording/Completed/Interrupted/Paused/Failed
    pub media_path: String,
    pub index_path: String,
    pub segment_count: u64,
    pub total_bytes: u64,
    pub missing_seqs: u64,           // 缺口账本：缺失分片数
    pub gap_count: u64,              // 缺口账本：缺口段数（连续缺失算一段）
    pub artifact_id: Option<String>, // 收尾后关联的成品
    pub merged_into: Option<String>, // 被哪个成品消费（防重复合并）
    pub split_reason: Option<String>,// 阈值切分/不连续/中断，首片为 None
}
```

### 2.3 Segment（媒体单元，秒级）

持久化形态是**媒体文件同目录的 `<stem>.idx`**（JSON Lines，一片一行），不是
`data/sessions/<session>/index.json`——分片是内联在媒体文件里的，索引必须跟着媒体文件走，
否则归档时搬了 mp4 却漏了索引，崩溃恢复就再也算不出「哪些片是完整的」。详见 §18 专题。

```rust
pub struct Segment {
    pub session_id: u64,
    pub seq: u64,                    // 归一序号（协议无关）
    pub bytes: u64,
    pub duration_ms: u64,
    pub hash: Option<String>,        // xxh3/blake3 前 8 字节 hex（可选）
    pub status: SegStatus,           // Present/Skipped/Failed
    pub file: Option<String>,        // 独立分片文件名；None = 内联在媒体文件里（本项目常态）
    pub offset: Option<u64>,         // 内联时在媒体文件里的字节偏移
    pub tfdt_patched: bool,          // 该片 tfdt 是否被补丁过
}
```

### 2.4 Artifact（成品，长期）

```rust
pub struct Artifact {
    pub id: String,
    pub session_id: u64,
    pub path: String,                // data/media/<platform>/<host>/<room>/<ts>.<ext>
    pub size_bytes: u64,
    pub duration_ms: u64,
    pub container: String,           // mp4/ts/flv
    pub verified: bool,              // 是否通过完整性校验（decode/时长/pts）
    pub suspect: bool,               // 质量校验判可疑（文件侧 .suspect 才是唯一真相，此处是镜像）
    pub created_at: i64,
    pub post_tasks: Vec<String>,     // 关联后处理 Task id
    pub source_sessions: Vec<u64>,   // 合并了哪些会话（按 part_no 顺序）
}
```

### 2.5 Task（后处理任务，分钟级、节点可续跑）

```rust
pub struct Task {
    pub id: String,
    pub artifact_id: String,
    pub pipeline: Vec<TaskNode>,     // DAG 节点序列/图
    pub status: TaskStatus,          // Pending/Running/Done/Failed/Cancelled
    pub cursor: usize,               // 当前节点索引（续跑）
    pub progress: f32,               // 0..1（来自节点 PROGRESS:）
    pub error: Option<String>,
    pub claim: Option<String>,       // claim 持有者（进程标识+启动时间），空 = 无人持有
    pub heartbeat_at: i64,           // 心跳（ms），Running 任务靠它判活
    pub created_at: i64,
    pub updated_at: i64,
}
pub struct TaskNode {
    pub name: String,
    pub params: serde_json::Value,
    pub status: TaskStatus,
    pub config_fingerprint: Option<String>, // 节点配置指纹，变了才重跑
}
```

### 2.6 ID 与 URL 归一

- **Room.id** = `hex(blake3(归一化 live_url))` 前 16 字节；归一化 = 去 query 追踪参数、小写 host、去尾斜杠。稳定，跨重启不变。
- **Session/Artifact/Task.id** = `时间戳(ms) + 短随机`，单调可排序，避免 UUID v4 不可排序问题。
- 前端仅以 `id` 为主键与路由参数，绝不解析 URL 决定行为。

---

## 3. REST API 端点总表

> 基础前缀 `/api`。默认监听 `127.0.0.1:PORT`（本机，可选 `--bind`/`--auth`）。所有含凭据的响应脱敏。

### 3.1 应用信息与系统

| 方法 | 路径 | 说明 | 响应要点 |
|---|---|---|---|
| `GET` | `/api/info` | 应用信息 | `{name, version, api_version, build, os, platform_matrix_version}` |
| `GET` | `/api/app_state` | 四切片初始快照（与 SSE 首帧 `payload` 同形） | `{rooms, platforms, settings, events, config_version}` |
| `GET` | `/api/system` | 房间/磁盘/告警运维快照 | `{rooms_total, rooms_live, rooms_recording, rooms_failed, rooms_paused, max_concurrent, uptime, disk, disk_low, alert_enabled}` |
| `GET` | `/api/stats` | 观测统计 | `{uptime, rooms{total,live,recording,failed,by_state}, sessions{total,active,by_protocol}, recordings{total,finished,total_size,total_duration,total_gaps}, post{completed,failed}, process}` |
| `GET` | `/api/system/load` | CPU/内存/进程分账 | `{cpu, mem_used, mem_total, at_ms, process}` |
| `GET` | `/api/system/disk` | 各磁盘水位 | `[{role, domain, path, total, free, used_pct, low, level}]` |
| `GET` | `/api/system/self_update` | 检查更新 | `{current, latest, has_update, notes, platform, size, can_replace, reason}` |
| `POST` | `/api/system/self_update` | 触发自更新 | 事务替换二进制+重启，进度走 SSE `update-progress` |
| `GET` | `/api/alert/status` | 告警渠道状态 | `{channels, list:[{label,kind}], notify_on, min_interval_ms, dedupe_entries, received, filtered, deduped, sent, failed}` |
| `POST` | `/api/alert/test` | 逐渠道发测试消息 | `{ok, channels, results:[{label,kind,ok,attempts,status,error,code}]}` |
| `POST` | `/api/alert/config` | 整体替换告警配置并热重载（凭据只写不回显，`***` 按同下标沿用旧值） | `{webhook,min_interval,notify_on,channels:[{kind,url,extra}]}` → `{ok,changed,version,before,channels}` |
| `GET` | `/api/proxy/status` | 三腿代理状态（脱敏） | `{generation, fallback, backups, legs:[{leg,direct,endpoint,has_auth,degraded}], degraded_total}` |
| `POST` | `/api/proxy/test` | 单腿真实探测 | `{leg, direct, endpoint, ok, latency_ms, status, exit_ip, exit_loc, failure, hint, error, drift}` |
| `POST` | `/api/proxy/reload` | 热加载三腿客户端 | `{changed, direct, generation, summary}` |
| `GET` | `/api/cache` | 可再生缓存占用 | `{bytes, files, items:[{path,bytes,exists}], cdn_samples, schedule_samples, cdn_model, schedule_model, dir}` |
| `POST` | `/api/cache/clear` | 清空可再生缓存 | `{freed_bytes, removed, cdn_samples, schedule_samples}` |
| `GET` | `/api/cover?u=<url>` | 封面图（取一次后走本地缓存） | 图片字节；失败时 1×1 透明 PNG + `x-cover-error` 头 |
| `GET` | `/api/cover/stat` | 封面缓存占用 | `{entries, files, bytes, indexed_bytes, dir}` |
| `DELETE` | `/api/cover` | 清空封面缓存 | `{entries, files, bytes, indexed_bytes, dir}` |
| `POST` | `/api/secret` | 按需读单个凭据明文 | `{field}` → `{field, value}` |

> `GET /api/system/self_update` 在 `update.manifest_url` 为空时**不发任何网络请求**，直接回 `has_update:false` + `reason` 说明原因（离线部署是常态）；清单拉取失败也走同一形状，把错误放在 `reason` 里而不是回 5xx——检查更新失败不该让前端整页报错。
>
> `POST /api/system/self_update` 要求 `update.allow_self_replace: true`，且请求体必须带 `confirm` **回显当前版本**（防止前端误触把正在录 20 路的进程重启掉）；版本不比当前新时回 `{ok:false, reason:"already_latest"}`，除非带 `force:true`。
>
> **封面统一走 `/api/cover`，前端不再直连任何外站图片域名。** 各平台封面（鲍鱼子平台 logo、房间头像、Stripchat 缩略图）都是外站 URL：会失效（实测鲍鱼 9 个子平台里 7 个已 404）、会拖慢列表首屏、会把用户 IP 与 Referer 送给每个图片域名。所以 `<img src>` 一律换成 `/api/cover?u=<原 URL>`，后端取一次落 `data/covers/<sha256(url)>`（同 URL 恒得同一键，这就是「后面可以直接复用」）。三条约束：①**只存 `image/*`**，按魔数判（`Content-Type` 常是 `text/html` 的 404 页，信它会把错误页当图存）；②单张上限 5 MiB；③**失败也缓存**（负缓存 10 分钟，正缓存 7 天）。失败时回 **200 + 1×1 透明 PNG** 而不是 404：`<img>` 收到 404 会触发 `onerror`，但「这张封面本来就没有」与「刚失效了」在 UI 上是同一件事，回 404 会逼前端维护两套状态。真实原因在 `x-cover-error` 头（百分号编码，HTTP 头不能含中文），命中/负缓存/新失败由 `x-cover-cache: hit|neg|miss` 区分。
>
> `POST /api/secret` 是**唯一**能拿到凭据明文的通道，也是「密码眼睛」按钮的实现：`GET /api/config` 永远吐 `***`，用户想核对已保存的密码时前端只能单字段读一次。白名单在 `crates/httpd/src/secret_api.rs` 的 `READABLE`（`platforms_cfg.{id}.password|cookie`、`mouflon.auth_token`、`net.proxy_auth.{api|cdn|browse}.{username|password}`），**枚举允许而不是排除敏感**——新增凭据字段默认读不到，得显式加进去。白名单外回 `403 secret.not_readable`，字段不存在回 `404 secret.no_such_field`。三条边界：①走受保护路由，开了鉴权必须先登录；②handler 无任何 `tracing`，明文不进日志/事件流；③响应只回一个字段，不做批量导出。
>
> `POST /api/alert/test` **绕过 `alert.notify_on` 过滤与去重**、不写通知中心、不计入投递统计（理由见 `18-通知与告警分发` §9）：否则用户点「测试」时若 `notify_on` 没列该分类，会得到 0 个渠道，误以为渠道配错了。

### 3.2 房间

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/rooms` | 全部房间（含运行态） |
| `GET` | `/api/rooms/{id}` | 单房间详情 |
| `POST` | `/api/rooms` | 新增房间 `{url, platform?, name?, profile?, cover?}`；`cover`（http/https 原图 URL）仅创建时生效，直接播种运行态让列表立刻显示封面（图片仍由 `/api/cover` 落盘缓存） |
| `PUT` | `/api/rooms/{id}` | 更新（单字段原子更新见 §3.7） |
| `DELETE` | `/api/rooms/{id}` | 删除（同时解除武装并收尾，防「删掉再添加同 URL」带着旧武装立刻开录） |
| `POST` | `/api/rooms/{id}/start` | 武装（armed=true）并立即开始探测/录制；武装状态跨场次保留 |
| `POST` | `/api/rooms/{id}/stop` | 解除武装并收尾当前 Session。`enabled` 保持 true 继续探测在线状态；**探测到在播也不再自动开录**，直到用户再次 `start`。新加房间默认未武装，因此添加后不会立即录制 |
| `POST` | `/api/rooms/{id}/probe` | 一次性探测开播状态（不入持久态） |
| `GET` | `/api/rooms/{id}/sessions` | 该房间历史 Session 列表 |
| `GET` | `/api/rooms/{id}/artifacts` | 该房间成品列表 |

**房间对象响应**（`GET /api/rooms` 元素，序列化自 §2.1）：

```json
{
  "id": "a1b2c3d4e5f60718",
  "live_url": "https://live.douyin.com/123456",
  "platform": "douyin",
  "profile": null,
  "enabled": true,
  "runtime": {
    "state": "Recording",
    "live_status": "live",
    "host_name": "某某主播",
    "room_name": "标题",
    "stream_plan": {"protocol": "flv", "format": "flv", "quality": "origin"},
    "current_session": 1712,
    "last_error": null,
    "notify_enabled": true,
    "recorder": {"session_id": 1712, "bytes": 734003200, "segments": 412, "gaps": 0, "duration_ms": 245000}
  }
}
```

### 3.3 平台能力矩阵

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/platforms` | 平台能力矩阵（前端据此渲染平台下拉与字段） |
| `GET` | `/api/platforms/{id}` | 单平台详情（支持的协议/需要的凭据/字段 schema） |
| `POST` | `/api/platforms/{id}/test` | 用该平台适配器试跑一条链接（不建房间、不落库、不改运行态） |
| `POST` | `/api/platforms/{id}/health` | 探测该平台**入口域名与 CDN 域名**的连通性（不涉及任何直播间） |
| `POST` | `/api/agora/sign_test` | 用 `agora.identity_file` 现场签发一次半糖（kiwi 9875）Agora token（自检） |

> `POST /api/agora/sign_test` 请求体 `{channel?, uid?}`（`channel` 省略/空串 = 取**半糖在线列表第一个房间**的真实频道，走完整「列表 → 房间详情 → real_room_id → kiwi 签发」链路；`uid` 空串表示由身份文件补全），响应 `{channel, uid, app_id, token_prefix, token_len, elapsed_ms}`。**响应不含 token 本体**：token 是可直接进房的凭据，只回前缀/长度确认签发成功；未配置 `agora.identity_file` 时返回 `agora.identity_missing`，列表为空/房间未开播/签发失败分别返回 `baoyu.no_rooms` / `baoyu.room_offline` / `agora.sign_failed`。

**平台对象**：

```json
{
  "id": "douyin",
  "name": "抖音",
  "kind": "platform",
  "form": "multi_cdn",
  "protocols": ["hls", "flv"],
  "needs_credential": false,
  "priority": "P1",
  "fields": [
    {"key":"quality","type":"select","options":["origin","uhd","hd","sd","ld"],"default":"origin"},
    {"key":"host","type":"text","default":"https://live.douyin.com"},
    {"key":"cookie","type":"textarea","default":""}
  ]
}
```

`kind` 只有两个值：

| 值 | 含义 | 出现在哪 |
|---|---|---|
| `platform` | 有「房间号 / 房间链接」概念的直播平台 | 「平台管理」卡片网格、添加房间时的平台下拉 |
| `transport` | 收流通道，没有房间号，靠链接自带凭据（目前只有 `agora`） | 「平台解密 → Agora」 |

Agora 是实时音视频 SDK（声网），被一批平台当底层传输用。它**仍然留在能力矩阵里**——`create_room` 用矩阵校验平台合法性，摘掉条目会让 `agora://` 房间报 `room.unknown_platform`；但 `kind` 把它从平台列表里分流出去，否则用户会以为「填个房间号就能录」。过滤走 `capability::platforms_only()` / `capability::transports_only()`。

> `form` 是取流形态（决定复用哪套收流实现），**不能从 `protocols` 反推**；取值与语义见 `3-专题/23-平台谱系与优先级清单.md` §2/§6。`GET /api/platforms/{id}` 额外回 `admission`（接入计划）。

> `fields[].type` 有四种：`select`（下拉）、`text`（单行）、`password`（单行密文，前端遮挡 + 眼睛开关）、`textarea`（多行，Cookie 这类整段请求头用）。**登录凭据必须声明成 `password` 而不是 `text`**：落点一样（都进 `PlatformConfig` 结构体字段），差别只在前端遮不遮——声明成 `text` 会让密码在弹窗里明文回显，而同一张卡下面还挂着「接口永不回显真实值」，自相矛盾。字段的**落点由 `state.rs` 决定**：`username`/`password`/`cookie`/`language`/`preferred_codec` 落 `PlatformConfig` 结构体字段（走掩码判定），其余声明的 key 落 `extra`。矩阵只声明「有哪些字段」，不声明落点——两处各管一件事，改落点不用动矩阵。

> `POST /api/platforms/{id}/test` 请求体 `{"url": "..."}`，响应同 `ProbeResult`，另带 `stream_error`（解析取流失败的原因，成功时缺省）。它与 `POST /api/rooms/{id}/probe` 的分工：后者作用于已存在的房间并写运行态；前者是平台自检，平台一个房间都没有也能用。

> `POST /api/platforms/{id}/health` 无请求体。响应 `{platform, use_proxy, ok, passed, total, targets[], hint?}`，
> 每个 target 是 `{label, url, leg, direct, ok, status, latency_ms, failure, hint, error}`。
> 与 `/test` 的分工：`/test` 回答「这条房间链接能不能解析出流」（要一条真实直播间链接），
> `/health` 回答「这台机器连不连得上这个平台」（不需要任何直播间）。后者的必要性：平台连不上时
> `/test` 只报 `Network`/`Upstream`，看不出是被墙、代理出口不对还是平台挂了；而只测入口域名会误判——
> 实测 `zh.stripchat.com` 超时（被墙）但 5 条 `doppiocdn.*` CDN 全通，真录制走的正是 CDN。
> 域名清单与走哪条腿由 `crates/sources/src/health.rs` 给出（入口走 `api` 腿、CDN 走 `cdn` 腿），
> 平台换域名只改一处。`use_proxy=false` 是硬约束：探测也不绕代理，否则会出现「探测报通、实际录制失败」。

### 3.3.1 MOUFLON 密钥表

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/mouflon` | Worker 配置概况（`worker_url` / `has_auth_token` / `sync_interval`）+ 密钥表统计（`keys` / `builtin` / `with_keystream`） |
| `GET` | `/api/mouflon/keys` | 全表：`[{pkey, pdkey, has_keystream, builtin}]` |
| `POST` | `/api/mouflon/keys` | 新增或**覆盖**一条：`{pkey, pdkey?, keystream?}`，后两者至少给一个 |
| `DELETE` | `/api/mouflon/keys/{pkey}` | 删一条，回被删的 `pkey`；不存在返 404 |
| `POST` | `/api/mouflon/sync` | 立刻拉一次 Worker，回 `{added, total}` |

> 密钥表本体在进程内存（`Engine::mouflon`），`config.yml` 只有 `mouflon.{worker_url,auth_token,sync_interval}` 三个键。
> 这组端点的用途：用户从浏览器控制台抠到新 `pkey/pdkey` 时能写进去；能看到「现在有几条、哪些是内置的」；
> 换 pkey 后能手动清掉「匹配成功但解不开」的旧条目。
> `POST /api/mouflon/keys` 是**覆盖写**而非补缺——用户手贴同 pkey 的新 pdkey，意图就是「用我这条」。
> `pdkey` 不脱敏（它是解密密钥，不是登录凭据，且 pkey 本就明文出现在 m3u8 里）；
> `auth_token` 由 `crates/config/src/mask.rs` 遮，`PUT /api/config` 的掩码回写静默无操作（`skipped: masked`）。

> 平台谱系与优先级见 `3-专题/23-平台谱系与优先级清单.md`。

### 3.4 配置

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/config` | 结构化配置（脱敏） |
| `PUT` | `/api/config` | 保存配置（热加载；敏感字段掩码=不改）。**两种体形态**：`{field, value, version?}` 单字段原子更新（推荐，见下），或整份配置替换 |
| `GET` | `/api/raw-config` | 原始 YAML 文本（脱敏或按白名单） |
| `PUT` | `/api/raw-config` | 保存整份 YAML（校验 schema 后落盘） |

**单字段更新体**（`PUT /api/config`）：

```json
{ "field": "recorder.interval", "value": 120, "version": 7 }
```

- `field` 是 `a.b[2].c` 形式的路径，只允许 ASCII 标识符、点、方括号十进制下标，**不支持通配**。
- `value` 类型必须与字段匹配（整数/布尔/字符串），类型不符返 `400 config.bad_value`。
- `version` 可选；与当前版本不等返 `409 config.version_conflict`，`detail` 为 `{submitted, current}`，客户端 `refreshConfig()` 后重试。
- 值未变返 `200 {changed: false}`，**不取号**——否则其它客户端的锁会无端失效。
- **值等于掩码（`***`，兼容旧版 `ab***yz`）视为「不修改」**，返 `200 {changed:false, skipped:"masked"}`。这是前端正常路径：`GET /api/config` 吐脱敏值，弹窗把它逐字段打回时密码框里预填的就是掩码。报错会让整批字段更新中断。
- 响应与整份替换同形：`{changed, version, notify, proxy}`。

**`profiles.<id>.*` 的写入口**（设置页「通用配置 + 平台独立配置」）：`kind`、`poll_base_sec`、`pipeline_ref`、`storage_root`、`probe_budget.{max_inflight,min_interval_ms}`、`disk_watermark.{warn_pct,stop_pct,reserve_bytes}`、`retention.{max_retain_days,max_total_gb,max_items,delete_suspect_first}`、`nsfw_guard.{blur_thumbnails,skip_sensitive_frames,blur_radius,require_confirm}`、`platform_proxies.<平台>.{api,cdn,browse}`、`platform_overrides.<平台>.{kind,poll_base_sec,storage_root,probe_max_inflight,probe_min_interval_ms}`。

- **不存在「新增配置档」**：`profiles.<id>` 里的 `<id>` 必须已存在（当前只有 `default`），写不存在的 id 返 `400 config.bad_value`「域 Profile `x` 不存在」。`profiles.default` 就是**通用配置**，全平台共用。
- **平台独立配置是覆盖而不是副本**：`platform_overrides.<平台>.*` 写 `0`（数值）/ 空串（路径）等于「跟随通用」，负值返 `400`。五项各自的继承链（`kind` 是枚举，写空串 = 跟随通用；写别的返 `400`）：
  - `kind`：平台 → 通用 `kind`（缺省 `fsw`），取值走 `kind_for(platform)`；决定该平台的 NSFW 打码默认值与归档标记
  - `poll_base_sec`：平台 → 通用 `poll_base_sec` → `recorder.interval`，取值走 `poll_base_sec_for(platform)`
  - `storage_root`：平台 → 通用 `storage_root` → `output.staging`/`output.archive`，展开成 `<root>/staging`、`<root>/archive`，取值走 `storage_roots_for(platform)`
  - `probe_max_inflight` / `probe_min_interval_ms`：各自独立走 平台 → 通用 `probe_budget.*` → 出厂 4 / 250ms，取值走 `probe_budget_for(platform)`
- **探测预算是每平台一个桶**：`Scheduler.budgets` 是 `BTreeMap<String, ProbeBudget>`，键为平台名。许可取用后必须还回**同一个桶**，否则并发计数串台。
- `platform_proxies.<平台>.<腿>` 写空串 = 该腿不覆盖（回落 `net.proxies.*`）；非空必须是 `scheme://host[:port]`。配置入口在「网络代理 → 详细配置 → 平台独立出口」，与全局三腿同一个弹窗；「平台配置」页不再重复提供这一项。

> 参考 `refs/bililive-go/docs/API.md` 的 `/api/config`、`/api/raw-config` 双形态（结构化 vs 原文）。字段口径以 `config.yml`（与旧 `refs/girlcams/app/config.yml` 1:1）为准，见 20-执行与运维 §1。

### 3.5 录制会话 / 成品 / 后处理

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/sessions/{id}` | Session 详情（含缺口账本） |
| `GET` | `/api/artifacts` | 成品列表（分页/筛选） |
| `DELETE` | `/api/artifacts/{id}` | 删除成品（精确路径，非通配） |
| `GET` | `/api/artifacts/{id}/download` | 流式下载 |
| `POST` | `/api/artifacts/{id}/post` | 对成品跑后处理流水线 `{pipeline:[...]}` |
| `GET` | `/api/tasks` | 后处理任务列表 |
| `GET` | `/api/tasks/{id}` | 任务详情（进度/游标） |
| `POST` | `/api/tasks/{id}/cancel` | 取消任务 |

### 3.6 文件系统浏览器

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/fs/list?path=` | 列目录（限白名单根，防穿越） |
| `GET` | `/api/fs/stat?path=` | 文件信息 |
| `POST` | `/api/fs/mkdir` | 建目录 |
| `POST` | `/api/fs/rename` | 重命名 |

> 路径必须规范化并限制在配置的媒体根内（拒绝 `..`、绝对越界、符号链接逃逸）。

### 3.7 单字段原子更新

房间/设置的局部修改走 `PUT` + body `{"field": "...", "value": ...}` 语义，服务端只改该字段、不动其它并发改动（乐观锁 `version`），避免整对象覆盖丢更新。

---

## 4. SSE 事件协议（`/api/events`）

单一 SSE 通道，事件类型用 `event:` 字段区分：

| event | data | 说明 |
|---|---|---|
| `snapshot` | `{version, payload:{rooms, platforms, settings, events, config_version}}` | **首帧全量**，连接即发 |
| `rooms` | `{items:[Room], version}` | 房间增量（新增/更新/删除，含软删标记） |
| `platforms` | `{items, version}` | 平台矩阵变更 |
| `settings` | `{items, version}` | 设置变更 |
| `event` | `{kind, level, room, message_key, detail, ts}` | 事件总线（通知中心/日志） |
| `update-progress` | `{phase, done, total, pct}` | 自更新/流式下载进度 |
| `fs-change` | `{path, op}` | 文件监听防抖 400ms 后的变更广播 |
| `heartbeat` | `{}` | 心跳（保活） |

- **增量合并规则**：客户端比较 `version`，`incoming.version <= local.version` 丢弃（防旧覆盖）。
- **两套版本号，不可混用**（这是踩过的坑，务必分清）：

  | 名字 | 来源 | 语义 | 用途 |
  |---|---|---|---|
  | `version`（帧外层） | `AppState::next_frame_version()` | SSE **帧号**，每次发帧自增 | 前端丢弃过期帧 |
  | `config_version`（载荷内） | `ConfigEditor::version()` | 配置**乐观锁号**，每次配置真实变更自增 | `PUT /api/config` 原样回传，不符返 409 |

  同一字段名 `version` 早期在两条通道上装了两个数（帧号 1565 / 锁号 0），前端只存一个 ref，SSE 首帧把锁号顶掉后用户点保存必然 409。现在 `GET /api/app_state` 与 SSE 首帧的**载荷**一律只装 `config_version`，帧号只出现在 SSE 帧外层。
- **断连重连**：`EventSource` 断开 3s 起指数退避（上限 60s），重连靠首帧 `snapshot` 补状态，不依赖断连期间事件。
- 见 `16-L7接入层.md` §12.8 事件总线 / §12.4 增量渲染。

---

## 5. WebSocket 契约（可选）

若需双向（如批量操作回执、实时进度推送密度更高）可用 WS，与 SSE 互补不替代：
- 路径 `/ws`；帧格式 JSON `{op, id, payload}` / `{op:"ack"/"err", id, payload}`。
- 消息类型：`subscribe`（订阅 room 集合）、`batch`（批量启停）、`progress`（任务进度）。
- 断线语义同 SSE（可重放最近 N 条或用快照重建）。
- 首版以 SSE 为主，WS 作为增强项，非必须。

---

## 6. 兼容性与版本

- `api_version` 语义化（`major.minor`）；`major` 变更 = 破坏性字段/端点调整，前端按 `major` 切兼容分支。
- 新增字段一律**向后兼容**（前端忽略未知字段）；废弃字段先标记 `deprecated` 保留一个小版本再移除。
- 数据迁移：`data/` 内持久对象带 `schema_version`，升级时按迁移脚本递进；不兼容升级先备份。
- 契约测试：`tests/` 放 API 契约快照测试（响应对 schema 校验），CI 拦截破坏性变更。

---

*本表是前后端共同遵守的稳定契约。任何模型/端点变更：先改本表 → 改 `16-L7接入层` 实现 → 补契约测试，三步不可省略。*
