// 后端契约类型（`docs/1-架构/04-数据模型与API契约.md`）。
//
// **前端不定义自己的模型**：所有字段名、枚举值都照抄后端序列化结果。前端
// 多造一层 `camelCase` 映射，会在后端加字段时静默丢数据，而没人会去改映射。

export interface ApiErrorBody {
  error: {
    code: string
    message: string
    detail?: unknown
  }
}

/** 房间运行态（只读派生，重启后重建）。 */
export interface RoomRuntime {
  state: string
  live_status: string
  /** 是否有主播在线（公开/私秀/P2P/群秀都为 true；旧后端可能不带）。 */
  online?: boolean
  /** 在线二级形态：lobby/private/ticket/p2p/group_show；非在线为空串。 */
  online_kind?: string
  host_name: string
  room_name: string
  /** 封面图原始外站 URL（可能为 null）。展示时用 `coverUrl()` 包装。 */
  cover: string | null
  /** 平台侧房间类型（鲍鱼枚举：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级；其它平台恒 0）。 */
  room_type?: number
  stream_plan: StreamPlanTag | null
  current_session: number | null
  last_error: ErrorBrief | null
  notify_enabled: boolean
  /** 是否已开启监控（武装）：开播即录，相当于「监控」开关。 */
  armed?: boolean
  /** 录制中实时进度（未录制时不出现）。 */
  recorder?: RecorderProgress
}

/** 录制中实时进度（`RoomRuntimeView.recorder`，与参考实现同口径）。 */
interface RecorderProgress {
  session_id: number
  bytes: number
  segments: number
  gaps: number
  /** 已录制时长（毫秒）。 */
  duration_ms: number
}

interface StreamPlanTag {
  protocol: string
  format: string
  quality: string
}

interface ErrorBrief {
  code: string
  message: string
  at: number
}

export interface Room {
  id: string
  live_url: string
  platform: string
  profile: string | null
  enabled: boolean
  important: boolean
  name: string
  /** 历史主播名（不含当前名，最近使用的在末尾）。离线时行内展示靠它兜底。 */
  host_aliases: string[]
  runtime: RoomRuntime
}

export interface RoomList {
  rooms: Room[]
  version: number
}

export interface RoomInput {
  url?: string
  platform?: string
  name?: string
  enabled?: boolean
  important?: boolean
  profile?: string
  /** 封面原图 URL（仅创建时生效，用于添加后立刻显示）。 */
  cover?: string
  /** 主播名（仅创建时生效；来自添加弹窗的探测结果）。 */
  host_name?: string
  /** 房间标题（仅创建时生效）。 */
  room_name?: string
  /** 直播状态（仅创建时生效，live/offline/private/p2p/group_show…）。 */
  live_status?: string
}

/** `POST /api/rooms/batch` 的响应：成功房间 + 逐条失败原因。 */
export interface RoomBatchOutcome {
  rooms: Room[]
  errors: Array<{ index: number; code: string; message: string }>
}

/** 统一添加模型（`GET /api/platforms/{id}/add-model`）。 */
export interface SelectorOption {
  value: string
  label: string
  hint?: string
  parent?: string
}

export type SelectorOptions =
  | { type: 'static'; options: SelectorOption[] }
  | { type: 'dynamic'; source: string }

export interface SelectorSpec {
  key: string
  label: string
  group_label?: string
  kind: 'select' | 'cascade' | 'tri_state'
  options: SelectorOptions
  default: string
  required: boolean
  /** 维度语义说明（如排序「仅按规则排序，不过滤房间」）。 */
  hint?: string
}

export interface CandidateSpec {
  search: boolean
  paging: 'offset' | 'none'
  dynamic_options: boolean
  selectors: SelectorSpec[]
}

/** 方式一（文本框搜索添加）声明：全平台可用，单行输入。 */
export interface SearchSpec {
  enabled: boolean
  single_line: boolean
  hint: string
  resolve_only: boolean
}

export interface AddModel {
  platform: string
  search: SearchSpec
  candidate: CandidateSpec | null
}

export interface CandidateBadge {
  kind: string
  label: string
  tone: string
}

/** 统一候选卡片（`GET /api/platforms/{id}/candidates`）。 */
export interface CandidateRoom {
  key: string
  platform: string
  url: string
  name: string
  title: string
  cover: string | null
  online: boolean
  viewers: number
  adult: boolean
  promoted: boolean
  badges: CandidateBadge[]
}

export interface CandidatePage {
  items: CandidateRoom[]
  total: number
  next_offset: number | null
  has_more: boolean
}

export interface AddOptionsReply {
  options: SelectorOption[]
}

/** `GET /api/platforms/{id}/account`：统一登录态快照（替代各平台私有 state）。 */
export interface PlatformAccountSnapshot {
  state_supported: boolean
  login_supported: boolean
  guest_supported: boolean
  credential_login: boolean
  is_login: boolean
  kind: string
  label: string
  detail: string
  /** 已登录账号手机号（仅手机号登录平台且已持久化时非空）。 */
  mobile?: string
  net_fail: boolean
  /** 会员到期时间原文（仅会员态且平台提供时非空）。 */
  member_expire_at?: string
  /** 会员剩余天数（0 = 非会员/未知）。 */
  member_days?: number
  /** 是否 VIP（会员免次）。 */
  is_vip?: boolean
  /** 剩余观影次数（服务端 view_times）。 */
  view_times?: number
}

/** 登录 / 游客操作结果。 */
export interface PlatformLoginOutcome {
  ok: boolean
  message: string
}

/** 单个 Cookie 账号校验/余额结果（不含 Cookie 原值）。 */
export interface PlatformCookieAccountInfo {
  index: number
  user_id: string
  username: string
  coins: number
  valid: boolean
  error: string
}

/** 多账号 Cookie 校验结果。 */
export interface PlatformCookieCheckOutcome {
  ok: boolean
  message: string
  accounts: PlatformCookieAccountInfo[]
}

export interface PlatformField {
  key: string
  type: string
  options?: string[]
  default: string
  /** 统一模板中文标签（后端声明，前端不再维护 key→label 字典）。 */
  label?: string
  /** 统一模板分组：account / playback / connection / extension。 */
  section?: string
  /** 敏感字段（遮挡 + 眼睛回读）。 */
  secret?: boolean
  placeholder?: string
  /** 选项统一中文标签（values → label），前端不再维护选项字典。 */
  option_labels?: Record<string, string>
}

/** `GET /api/platforms` 的一项：能力矩阵 + 本机配置态。 */
/** `GET /api/meta/live-statuses` 的一项（后端是词表唯一来源）。 */
export interface LiveStatusMeta {
  value: string
  group: 'online' | 'offline' | 'pending' | 'blocked' | 'terminal'
  online_kind: string | null
  label: string
  color: string
}

export interface Platform {
  id: string
  name: string
  /**
   * 类别：`platform`（有房间号/房间链接）或 `transport`（收流通道）。
   * 收流通道没有「房间」概念（Agora 靠链接自带 app_id/channel/token），
   * 所以不进「平台管理」卡片网格，改渲染到「取流协议 → WebRTC 通道」。
   */
  kind?: 'platform' | 'transport'
  /** 是否聚合平台（一个入口聚合多个子平台，如鲍鱼/多彩）。 */
  aggregator?: boolean
  /** 协议形态枚举（flv / private_hls / webrtc / direct）。 */
  form?: string
  /** 协议形态中文名，后端下发。 */
  form_label?: string
  /** 取流路径复用的引擎（如「分片引擎 + 专用解密模块」）。手写平台为空串。 */
  reuses?: string
  /** 是否需要专用解密模块（私有加密平台如 stripchat/baoyu）。 */
  needs_crypto_module?: boolean
  /** 是否走 WebRTC 栈（与 HTTP 下载引擎完全不同的路径）。 */
  needs_webrtc?: boolean
  /** 是否 HLS 家族（要 m3u8 解析 + 分片调度）。 */
  is_hls?: boolean
  /** 接入前置条件（如「找到密钥变换规律」），后端按形态下发。 */
  prerequisites?: string[]
  /** 平台专属能力：前端据此决定入口，不再按平台名分支。 */
  capabilities?: {
    room_list: boolean
    candidate_search: boolean
    extra_modal: boolean
    login: boolean
  }
  /** 前端配置页的声明式附加面板（如 `sub_proxy`）。 */
  ui_features?: string[]
  /** 平台房间类型（如鲍鱼：免费大厅/门票/计时/密码/等级）。 */
  room_types?: Array<{ value: number; label: string; tone: string }>
  /** 平台实际会产出的直播状态（仅该适配器真实枚举，非全局词表）。 */
  live_statuses?: Array<{ value: string; label: string; color: string }>
  /** 统一登录能力描述：mode=account/cookie/guest/none + 能力位。 */
  auth?: {
    mode: string
    state: boolean
    login: boolean
    guest: boolean
    credential: boolean
  }
  /** 在线列表分类（后端下发；空/缺省表示无分类筛选）。 */
  room_tabs?: Array<{ value: string; label: string }>
  /**
   * 两级分类（如 BIGO 大洲 → 国家/地区）。非空时前端渲染两个联动下拉，
   * 第一级只做分组、不参与请求；此时 `room_tabs` 为空。
   */
  room_tab_groups?: Array<{
    value: string
    label: string
    tabs: Array<{ value: string; label: string }>
  }>
  /**
   * 地区筛选项（与 `room_tabs` 正交，可同时生效；空/缺省表示该平台不支持
   * 按地区筛选）。值为上游地区码，空串表示「全部地区」。
   */
  room_regions?: Array<{ value: string; label: string }>
  protocols: string[]
  needs_credential: boolean
  priority: string
  fields: PlatformField[]
  configured: boolean
  enabled: boolean
  use_proxy: boolean
  has_credential: boolean
  /** 平台插件版本（1.0.0 起；由 platforms/<id>/manifest.yml 声明）。 */
  version?: string
  /** 插件来源：bundled（内置 1.0.0）或 local（data/platforms 已安装版本）。 */
  plugin_source?: string
  /** 适配器形态：builtin / declarative / wasm。 */
  plugin_adapter?: string
  plugin_description?: string
}

/** 平台插件更新报告中的单条更新。 */
export interface PlatformPluginUpdate {
  id: string
  from: string
  to: string
}

/** 平台插件更新报告中的单条失败。 */
export interface PlatformPluginUpdateFailure {
  id: string
  error: string
}

export interface PlatformPluginUpdateReport {
  checked: number
  updated: PlatformPluginUpdate[]
  skipped: number
  failed: PlatformPluginUpdateFailure[]
  checked_at_ms: number
}

/** `GET /api/platforms` 附带的插件源状态。 */
export interface PlatformPluginRegistry {
  index_url: string
  auto_update: boolean
  check_interval_hours: number
  last_check_ms?: number | null
  last_error?: string | null
  last_report?: PlatformPluginUpdateReport | null
}

export interface PlatformPluginUpdateResponse {
  ok: boolean
  error?: string
  report?: PlatformPluginUpdateReport | null
  plugins?: Platform[]
}

export interface PlatformList {
  platforms: Platform[]
  matrix_version: number
  plugins?: PlatformPluginRegistry
}

interface PlatformView {
  id: string
  enabled: boolean
  use_proxy: boolean
  has_credential: boolean
  preferred_codec: string
}

/**
 * `GET /api/app_state` 的响应体，也是 SSE 首帧 `snapshot` 的 `payload`。
 *
 * `config_version` 是**配置乐观锁号**（`PUT /api/config` 要原样回传），
 * 与 SSE 帧外层的 `version`（帧号）是两个空间：帧号只用于丢旧帧。
 * 早期两者同名，SSE 首帧把帧号顶进这里，保存就永久 409。
 */
export interface AppSnapshot {
  rooms: RoomView[]
  platforms: PlatformView[]
  settings: Record<string, unknown>
  events: BusEvent[]
  config_version: number
}

interface RoomView {
  platform: string
  url: string
  name: string
  enabled: boolean
  important: boolean
  profile: string
}

export type EventLevel = 'debug' | 'info' | 'warn' | 'error'

type NotifyCategory =
  | 'recording'
  | 'post'
  | 'storage'
  | 'network'
  | 'platform'
  | 'system'

export interface BusEvent {
  seq: number
  at_ms: number
  level: EventLevel
  category: NotifyCategory
  message_key: string
  detail: Record<string, string>
  room: string | null
  session: number | null
}

export interface Notification {
  id: string
  event: BusEvent
  read: boolean
  silent: boolean
  dedupe_key: string | null
  repeat?: number
}

export interface InfoResponse {
  name: string
  version: string
  api_version: string
  build: string
  os: string
  arch: string
  platform_matrix_version: number
  uptime_ms: number
  auth_enabled: boolean
  config_version: number
}

export interface LoadResponse {
  cpu: number
  mem_used: number
  mem_total: number
  at_ms: number
  process: ProcessSample | null
}

export interface DiskEntry {
  path: string
  role: string
  /** 所属域 Profile（12§9.1：一域一水位，同盘多域各出一行）。 */
  domain?: string
  total?: number
  free?: number
  used_pct?: number
  low?: boolean
  level?: string
  error?: string
}

export interface SessionRecord {
  id: number
  room_id: string
  seq: number
  run_id: number
  part_no: number
  protocol: string
  platform: string
  host_name: string
  profile: string | null
  started_at: number
  ended_at: number | null
  status: string
  total_bytes: number
  segment_count: number
  artifact_id: string | null
  merged_into: number | null
}

export interface ArtifactRecord {
  id: string
  session_id: number
  room_id: string
  path: string
  size_bytes: number
  duration_ms: number
  container: string
  verified: boolean
  suspect: boolean
  created_at: number
  post_tasks: string[]
  source_sessions: number[]
}

export interface TaskRecord {
  id: string
  artifact_id: string
  pipeline: unknown[]
  status: string
  cursor: number
  progress: number
  error: string | null
  claim: string | null
  heartbeat_at: number
  created_at: number
  updated_at: number
}

export interface DirEntry {
  path: string
  name: string
  is_dir: boolean
  size: number | null
  mtime_ms: number | null
  executable: boolean
}

export interface DirListing {
  path: string
  parent: string | null
  entries: DirEntry[]
  roots: string[]
  /** 归档根（绝对路径）；文件页切「归档」用，不再靠目录名后缀猜。 */
  archive_root?: string
  /** 暂存根列表（绝对路径，首元素为默认 staging）。 */
  staging_roots?: string[]
}

export interface ProbeResult {
  live: boolean
  live_status: string
  host_name: string | null
  room_name: string | null
  /** 封面图原站地址；空则前端走占位块。 */
  cover?: string | null
  stream_plan: StreamPlanTag | null
  /** 解析取流地址失败的原因（仅 `/api/platforms/{id}/test` 会填）。 */
  stream_error?: string | null
}

/** 单文件的 ffprobe 规格（`/api/fs/probe` 的响应）。 */
export interface FsProbeResult {
  path: string
  format?: string | null
  duration?: number | null
  bitrate?: number | null
  video: {
    width: number | null
    height: number | null
    fps: number | null
    codec: string | null
  } | null
  audio?: string | null
}

export interface FieldUpdate {
  field: string
  value: unknown
  version?: number
}

export interface UpdateOutcome {
  changed: boolean
  version: number
  field: string
}

// ------------------------------------------------------------ 运行态统计

/** 单个房间状态计数（`/api/stats` 的 `rooms.by_state`）。 */
interface StateCount {
  state: string
  label: string
  count: number
}

/** 按协议统计的会话数（`/api/stats` 的 `sessions.by_protocol`）。 */
interface ProtocolCount {
  protocol: string
  count: number
}

/** 房间统计。 */
interface RoomsStats {
  total: number
  live: number
  recording: number
  failed: number
  by_state: StateCount[]
}

/** 会话统计。 */
interface SessionsStats {
  total: number
  active: number
  by_protocol: ProtocolCount[]
}

/** 录制累计统计。 */
interface RecordingsStats {
  total: number
  finished: number
  total_size: number
  total_duration: number
  total_gaps: number
}

/** 后处理统计。 */
interface PostStats {
  completed: number
  failed: number
}

/** 进程采样（`/api/system/load` 的 `process`、`/api/stats` 的 `process` 同源）。 */
interface ProcessSample {
  at_ms: number
  main_cpu: number
  main_memory: number
  module_cpu: number
  module_memory: number
  ffmpeg_cpu: number
  ffmpeg_memory: number
  other_cpu: number
  process_count: number
  ffmpeg_count: number
  ffmpeg_active: boolean
}

/** `GET /api/stats`。 */
export interface StatsView {
  uptime: number
  rooms: RoomsStats
  sessions: SessionsStats
  recordings: RecordingsStats
  post: PostStats
  process: ProcessSample | null
}

/** `/api/system` 的单块磁盘。 */
interface SystemDisk {
  role: string
  path: string
  free_gb: number
  total_gb: number
  used_pct: number
  low: boolean
  error: string | null
}

/** `GET /api/system`。 */
export interface SystemView {
  rooms_total: number
  rooms_live: number
  rooms_recording: number
  rooms_failed: number
  rooms_paused: number
  max_concurrent: number
  uptime: number
  disk: SystemDisk[]
  disk_low: boolean
  alert_enabled: boolean
}

/** `/api/cache` 里的单个缓存文件。 */
interface CacheFile {
  path: string
  bytes: number
  exists: boolean
}

/** `GET /api/cache`：`data/` 下可再生缓存的占用与样本/模型状态。 */
export interface CacheStatus {
  bytes: number
  files: number
  items: CacheFile[]
  cdn_samples: number
  schedule_samples: number
  cdn_model: boolean
  schedule_model: boolean
  dir: string
}

/** `GET /api/cover/stat` 的回包（封面缓存）。 */
export interface CoverStat {
  entries: number
  files: number
  bytes: number
  indexed_bytes: number
  dir: string
}

/** `POST /api/cache/clear` 的回包。 */
export interface CacheClear {
  freed_bytes: number
  removed: number
  cdn_samples: number
  schedule_samples: number
}

// ------------------------------------------------- 告警渠道（/api/alert/*）

/** 单个告警渠道（`label` 已脱敏，形如 `telegram#123456`）。 */
interface AlertChannel {
  label: string
  kind: string
}

/** `GET /api/alert/status`：渠道清单 + 过滤表 + 去重窗口 + 累计统计。 */
export interface AlertStatus {
  channels: number
  list: AlertChannel[]
  notify_on: string[]
  min_interval_ms: number
  dedupe_entries: number
  received: number
  filtered: number
  deduped: number
  sent: number
  failed: number
}

/** `POST /api/alert/test` 的逐渠道结果。 */
interface AlertTestResult {
  label: string
  kind: string
  ok: boolean
  attempts: number
  status: number | null
  error: string | null
  code: string | null
}

/** `POST /api/alert/test` 的回包。 */
export interface AlertTestReply {
  ok: boolean
  channels: number
  results: AlertTestResult[]
  /** 未配置任何渠道时的引导文案。 */
  hint?: string
}

// ------------------------------------------------- 代理三腿（/api/proxy/*）

/** 单腿状态（`endpoint` 已脱敏；直连时为空串）。 */
interface ProxyLegStatus {
  leg: string
  direct: boolean
  endpoint: string
  has_auth: boolean
  degraded: number
}

/** `GET /api/proxy/status`：三腿生效配置 + 兜底策略 + 降级计数 + 代数。 */
export interface ProxyStatus {
  generation: number
  fallback: string
  backups: number
  legs: ProxyLegStatus[]
  degraded_total: number
}

/** `POST /api/proxy/test` 的回包（一次真实探测）。 */
export interface ProxyProbeReply {
  leg: string
  direct: boolean
  endpoint: string
  ok: boolean
  latency_ms: number
  status: number | null
  exit_ip: string | null
  exit_loc: string | null
  failure: string
  hint: string
  error: string | null
  drift: unknown
}

/** `POST /api/agora/sign_test` 的回包（**不含 token 本体**）。 */
export interface AgoraSignTestResult {
  channel: string
  uid: string
  app_id: string
  token_prefix: string
  token_len: number
  elapsed_ms: number
}

/// 平台域名探测：单条域名的结果。
interface HealthTarget {
  label: string
  url: string
  /// `api` / `cdn`。
  leg: string
  /// 本次是否走直连（平台 `use_proxy=false` 时恒为 true）。
  direct: boolean
  ok: boolean
  status: number | null
  latency_ms: number
  /// `none` / `timeout` / `dns` / `tls` / `connect_refused` / `transport` / `auth_required` / `invalid_url`。
  failure: string
  hint: string
  error: string | null
}

/// 平台域名探测：整个平台的结果。
export interface PlatformHealth {
  platform: string
  use_proxy: boolean
  ok: boolean
  passed: number
  total: number
  targets: HealthTarget[]
  /// 平台没有可枚举域名时的说明。
  hint: string | null
}

/** MOUFLON 密钥表概况（`GET /api/mouflon`）。 */
export interface MouflonView {
  worker_url: string
  has_auth_token: boolean
  sync_interval: number
  keys: number
  builtin: number
  with_keystream: number
}

/** 一条 MOUFLON 密钥（`GET /api/mouflon/keys`）。 */
export interface MouflonKey {
  pkey: string
  pdkey: string | null
  has_keystream: boolean
  builtin: boolean
}

/** Worker 同步结果（`POST /api/mouflon/sync`）。 */
export interface MouflonSyncReply {
  added: number
  total: number
}
