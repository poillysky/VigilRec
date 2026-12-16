// REST 客户端（`/api/*`）。
//
// 三条铁律：
// 1. **错误体统一解析**：后端所有非 2xx 都是 `{error:{code,message,detail}}`，
//    这里统一转成 `ApiError` 抛出，调用方只处理一种形状。
// 2. **token 只存内存 + localStorage**，且 SSE 走 query（`EventSource` 无法设头）。
// 3. **写操作一律等后端确认**：不做本地乐观更新，版本号由后端返回。

import type {
  BaoyuLoginReply,
  BaoyuTokenState,
  BaoyuPlatformsReply,
  BaoyuRoomsReply,
  BigoRoomsReply,
  Fc2RoomsReply,
  NsfwRoomsReply,
  PandatvStateReply,
  SoopStateReply,
  SoopCategoryTheme,
  StripchatRoomsReply,
  MouflonKey,
  MouflonSyncReply,
  MouflonView,
  PlatformHealth,
  AlertStatus,
  LiveStatusMeta,
  AlertTestReply,
  ApiErrorBody,
  AppSnapshot,
  ArtifactRecord,
  BusEvent,
  CacheClear,
  CacheStatus,
  CoverStat,
  DirListing,
  FsProbeResult,
  DiskEntry,
  FieldUpdate,
  InfoResponse,
  LoadResponse,
  Notification,
  PlatformList,
  AgoraSignTestResult,
  ProbeResult,
  ProxyProbeReply,
  ProxyStatus,
  Room,
  RoomBatchOutcome,
  RoomInput,
  RoomList,
  SessionRecord,
  StatsView,
  SystemView,
  TaskRecord,
  UpdateOutcome,
} from './types'

const TOKEN_KEY = 'vigilrec.token'

/** SSR（Next 静态导出的构建期预渲染）没有 localStorage，读不到就是 null。 */
function readStoredToken(): string | null {
  if (typeof window === 'undefined') return null
  try {
    return window.localStorage.getItem(TOKEN_KEY)
  } catch {
    return null
  }
}

let token: string | null = readStoredToken()

export function getToken(): string | null {
  return token
}

export function setToken(next: string | null): void {
  token = next
  if (typeof window === 'undefined') return
  try {
    if (next) window.localStorage.setItem(TOKEN_KEY, next)
    else window.localStorage.removeItem(TOKEN_KEY)
  } catch {
    // 隐私模式/存储被禁：写盘失败不能影响内存里的登录态
  }
}

/** 后端错误（保留 `code` 供 i18n 查表）。 */
export class ApiError extends Error {
  readonly code: string
  readonly status: number
  readonly detail: unknown

  constructor(status: number, code: string, message: string, detail?: unknown) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.detail = detail
  }

  /** 是否「需要重新登录」。 */
  get isAuthError(): boolean {
    return this.status === 401
  }
}

function authHeaders(): Record<string, string> {
  const t = token
  return t ? { Authorization: `Bearer ${t}` } : {}
}

/**
 * 单次请求超时：后端重启、代理挂死或连接被丢弃时，`fetch` 可能长时间
 * pending——不设上限会让按钮永远停在「登录中…」、页面永远 loading。
 */
const REQUEST_TIMEOUT_MS = 60_000

async function request<T>(
  method: string,
  path: string,
  body?: unknown,
  opts?: { keepalive?: boolean },
): Promise<T> {
  const headers: Record<string, string> = { ...authHeaders() }
  let payload: BodyInit | undefined
  if (body !== undefined) {
    headers['Content-Type'] = 'application/json'
    payload = JSON.stringify(body)
  }
  const ctrl = new AbortController()
  let timedOut = false
  const timer = setTimeout(() => {
    timedOut = true
    ctrl.abort()
  }, REQUEST_TIMEOUT_MS)
  let resp: Response
  let text: string
  try {
    resp = await fetch(path, {
      method,
      headers,
      body: payload,
      signal: ctrl.signal,
      keepalive: opts?.keepalive,
    })
    // 读 body 也在超时保护内：只等头返回就清计时器的话，body 挂住会永远 pending。
    text = await resp.text()
  } catch (e) {
    if ((e as Error)?.name === 'AbortError') {
      // 只有我们自己计时器触发才算超时；页面刷新 / HMR 取消的请求原样冒泡，
      // 不能谎报成「请求超时」，否则 AuthProvider 会误判成服务端不可达。
      if (!timedOut) throw e
      throw new ApiError(
        0,
        'net.timeout',
        `请求超时（${REQUEST_TIMEOUT_MS / 1000}s）：${method} ${path}`,
      )
    }
    throw e
  } finally {
    clearTimeout(timer)
  }
  // 401 且本地有 token：说明 token 过期/失效，清掉并通知 AuthProvider 回登录页。
  // 例外：`/api/auth/status` 这类公开接口不触发，避免死循环。
  if (resp.status === 401 && token && !path.startsWith('/api/auth/')) {
    setToken(null)
    if (typeof window !== 'undefined') {
      window.dispatchEvent(new Event('vigilrec:unauthorized'))
    }
  }
  if (!resp.ok) {
    let code = `http.${resp.status}`
    let message = text || resp.statusText
    let detail: unknown
    try {
      const parsed = JSON.parse(text) as ApiErrorBody
      if (parsed.error) {
        code = parsed.error.code
        message = parsed.error.message
        detail = parsed.error.detail
      }
    } catch {
      // 非 JSON 错误体（网关返回的 HTML 之类）就用原文，至少能看出发生了什么。
    }
    throw new ApiError(resp.status, code, message, detail)
  }
  if (!text) return undefined as T
  const ct = resp.headers.get('content-type') ?? ''
  if (!ct.includes('application/json')) return text as unknown as T
  return JSON.parse(text) as T
}

// --------------------------------------------------------------- info/system

export const api = {
  info: () => request<InfoResponse>('GET', '/api/info'),

  systemLoad: () => request<LoadResponse>('GET', '/api/system/load'),

  systemDisk: () => request<DiskEntry[]>('GET', '/api/system/disk'),

  /** `GET /api/system`：房间/磁盘水位/并发上限/告警开关的运维快照。 */
  system: () => request<SystemView>('GET', '/api/system'),

  /** `GET /api/stats`：房间状态分布、会话协议分布、录制累计、后处理计数。 */
  stats: () => request<StatsView>('GET', '/api/stats'),

  /** `GET /api/cache`：`data/` 下可再生缓存（ML 样本/模型、CDN 评分账）的占用。 */
  cache: () => request<CacheStatus>('GET', '/api/cache'),

  /** `POST /api/cache/clear`：清空可再生缓存，回释放字节数与文件数。 */
  clearCache: () => request<CacheClear>('POST', '/api/cache/clear'),

  /** `GET /api/cover/stat`：封面缓存的条数/文件数/占用。 */
  coverStat: () => request<CoverStat>('GET', '/api/cover/stat'),

  /** `DELETE /api/cover`：清空封面缓存（与 ML 缓存分开，风险不对等）。 */
  clearCovers: () => request<CoverStat>('DELETE', '/api/cover'),

  // ---- MOUFLON 密钥表 ----
  // ---- 鲍鱼盒子：子平台 / 房间 / 会员登录
  // 聚合平台才有两级房间（子平台 → 房间），所以路径固定 `baoyu` 而不是
  // `/api/platforms/{id}/...`：写成通配会让 douyin/platforms 也命中再报 400。
  baoyuPlatforms: () => request<BaoyuPlatformsReply>('GET', '/api/platforms/baoyu/platforms'),
  baoyuRooms: (plat: number, q?: string) =>
    request<BaoyuRoomsReply>(
      'GET',
      `/api/platforms/baoyu/rooms?plat=${plat}${q ? '&q=' + encodeURIComponent(q) : ''}`,
    ),
  baoyuState: () => request<BaoyuTokenState>('GET', '/api/platforms/baoyu/state'),
  baoyuLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/baoyu/login'),
  baoyuGuestLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/baoyu/guest'),

  // ---- 多彩：与鲍鱼 449 同一后端，视图/选房/登录接口形态与鲍鱼一致
  duocaiPlatforms: () => request<BaoyuPlatformsReply>('GET', '/api/platforms/duocai/platforms'),
  duocaiRooms: (plat: number, q?: string) =>
    request<BaoyuRoomsReply>(
      'GET',
      `/api/platforms/duocai/rooms?plat=${plat}${q ? '&q=' + encodeURIComponent(q) : ''}`,
    ),
  duocaiState: () => request<BaoyuTokenState>('GET', '/api/platforms/duocai/state'),
  /** 批量在线真值（`f12==2`），返回 `room_id -> 是否在播`，卡片轮询用。 */
  duocaiOnline: async (ids: number[]): Promise<Record<string, boolean>> => {
    const r = await request<{ online: Record<string, boolean> }>(
      'GET',
      `/api/platforms/duocai/online?ids=${ids.join(',')}`,
    )
    return r.online
  },
  duocaiLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/duocai/login'),
  duocaiGuestLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/duocai/guest'),

  // ---- Pandatv：账密登录 + 登录态三态（19+ 可见性 = is_adult）
  pandatvState: () => request<PandatvStateReply>('GET', '/api/platforms/pandatv/state'),
  pandatvLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/pandatv/login'),

  // ---- SOOP：账密登录（LoginAction.php）+ 登录态两态（get_private_info）
  soopState: () => request<SoopStateReply>('GET', '/api/platforms/soop/state'),
  soopLogin: () => request<BaoyuLoginReply>('POST', '/api/platforms/soop/login'),
  // ---- SOOP：动态分类树（一级 + 二级，接口下发，不硬编码）
  soopCategories: () =>
    request<SoopCategoryTheme[]>('GET', '/api/platforms/soop/categories'),

  // ---- BIGO：官网在线房间列表（tab 为地区分类，q 为本地关键字过滤）
  bigoRooms: (tab: string, q?: string) =>
    request<BigoRoomsReply>(
      'GET',
      `/api/platforms/bigo/rooms?tab=${encodeURIComponent(tab)}${q ? '&q=' + encodeURIComponent(q) : ''}`,
    ),
  // ---- Stripchat：在线房间列表（tab 为分区，offset 翻页，q 由后端本地过滤）
  stripchatRooms: (tab: string, q?: string, limit = 99, offset = 0) =>
    request<StripchatRoomsReply>(
      'GET',
      `/api/platforms/stripchat/rooms?tab=${encodeURIComponent(tab)}&limit=${limit}&offset=${offset}${
        q ? '&q=' + encodeURIComponent(q) : ''
      }`,
    ),
  // ---- FC2：在线房间列表（tab=adult/all，后端本地分页）
  fc2Rooms: (tab: string, q?: string, limit = 120, offset = 0) =>
    request<Fc2RoomsReply>(
      'GET',
      `/api/platforms/fc2/rooms?tab=${encodeURIComponent(tab)}&limit=${limit}&offset=${offset}${
        q ? '&q=' + encodeURIComponent(q) : ''
      }`,
    ),
  /** 通用在线房间列表（Chaturbate / Cam4 等）；tab 为分类，region 为地区码。 */
  nsfwRooms: (
    platform: string,
    tab = 'all',
    q?: string,
    limit = 60,
    offset = 0,
    region = '',
  ) =>
    request<NsfwRoomsReply>(
      'GET',
      `/api/platforms/nsfw/rooms?platform=${encodeURIComponent(platform)}&tab=${encodeURIComponent(tab)}&limit=${limit}&offset=${offset}${
        region ? '&region=' + encodeURIComponent(region) : ''
      }${q ? '&q=' + encodeURIComponent(q) : ''}`,
    ),
  mouflon: () => request<MouflonView>('GET', '/api/mouflon'),
  mouflonKeys: () => request<MouflonKey[]>('GET', '/api/mouflon/keys'),
  mouflonAddKey: (pkey: string, pdkey?: string, keystream?: string) =>
    request<MouflonKey>('POST', '/api/mouflon/keys', { pkey, pdkey, keystream }),
  mouflonRemoveKey: (pkey: string) =>
    request<string>('DELETE', `/api/mouflon/keys/${encodeURIComponent(pkey)}`),
  mouflonSync: () => request<MouflonSyncReply>('POST', '/api/mouflon/sync'),

  // ---------------------------------------------------------- 告警 / 代理诊断

  /**
   * `GET /api/alert/status`：告警渠道清单（已脱敏）+ 过滤表 + 去重窗口 + 累计统计。
   *
   * 渠道数为 0 说明**告警没配**——24h 无人值守时这是最危险的静默失败，
   * 概览页必须把这件事显示出来，不能等出事了才发现没人收到通知。
   */
  alertStatus: () => request<AlertStatus>('GET', '/api/alert/status'),
  liveStatuses: () => request<{ items: LiveStatusMeta[] }>('GET', '/api/meta/live-statuses'),

  /**
   * `POST /api/alert/test`：给每个渠道发一条测试消息，回逐渠道结果。
   *
   * `only` 传某个 `label` 时只测那一个渠道（刚加完渠道想单独验证时用）。
   * 后端最坏 30s 才返回（单渠道 8s×3 次重试 + 退避），调用方要有等待态。
   */
  alertTest: (only?: string) =>
    request<AlertTestReply>('POST', '/api/alert/test', only ? { only } : {}),

  /**
   * `POST /api/alert/config`：整体替换告警配置并即时热重载。
   *
   * 凭据字段（`webhook` / 渠道 `url` / `extra`）只写不回显：前端把 `***`
   * 原样提交时后端按同下标沿用旧值。
   */
  alertUpdate: (body: {
    webhook: string
    min_interval: number
    notify_on: string[]
    channels: Array<{ kind: string; url: string; extra: string }>
  }) =>
    request<{ ok: boolean; changed: boolean; version: number; before: number; channels: number }>(
      'POST',
      '/api/alert/config',
      body,
    ),

  /**
   * `GET /api/proxy/status`：三腿生效配置 + 兜底策略 + 降级计数 + 代数。
   *
   * `generation` 每次热加载自增，前端据此判断「改完生效了没」。
   */
  proxyStatus: () => request<ProxyStatus>('GET', '/api/proxy/status'),

  /**
   * `POST /api/proxy/test`：对某条腿做一次真实探测，回延迟 / 出口 IP / 地区 /
   * 失败分类 / 处置建议。
   *
   * 不复用生产连接池——池里的旧连接可能还没被发现失效，会误报 ok。
   * 单次超时 8s（`PROBE_TIMEOUT_SECS`）。
   */
  proxyTest: (leg: string, direct = false) =>
    request<ProxyProbeReply>('POST', '/api/proxy/test', { leg, direct }),

  /**
   * `POST /api/agora/sign_test`：用 `agora.identity_file` 现场签一次半糖 token。
   *
   * 返回体不含 token 本体，只回前缀/长度；签发可能要多次 8003/9875 往返，
   * 调用方要有等待态。
   */
  agoraSignTest: (channel?: string, uid?: string) =>
    request<AgoraSignTestResult>('POST', '/api/agora/sign_test', { channel, uid }),

  /** `POST /api/proxy/reload`：改完 `config.yml` 后不重启也能让代理生效。 */
  proxyReload: () => request<{ generation: number; summary: string }>('POST', '/api/proxy/reload', {}),
  /** 成对写某腿认证。单字段 `updateField` 写不进去（成对校验）。 */
  proxyAuth: (leg: string, username: string, password: string) =>
    request<{ changed: boolean; version: number }>('PUT', '/api/proxy/auth', {
      leg,
      username,
      password,
    }),

  appState: () => request<AppSnapshot>('GET', '/api/app_state'),

  // ------------------------------------------------------------------ auth

  authStatus: () =>
    // keepalive：页面刷新 / dev HMR 全量刷新会打断在途请求，浏览器控制台记
    // net::ERR_ABORTED。这个探测不能丢（丢了登录态会闪回 loading），让请求
    // 能活过页面卸载。
    request<{
      enabled: boolean
      needs_setup: boolean
      has_password: boolean
      session_count: number
      username: string | null
    }>('GET', '/api/auth/status', undefined, { keepalive: true }),

  authSetup: (username: string, password: string) =>
    request<{ ok: boolean; username: string }>('POST', '/api/auth/setup', {
      username,
      password,
    }),

  authLogin: async (username: string, password: string) => {
    const out = await request<{ token: string; expires_ms: number }>(
      'POST',
      '/api/auth/login',
      { username, password },
    )
    setToken(out.token)
    return out
  },

  /** 已登录态下修改用户名+密码；成功后旧会话全部失效，需用新凭据重新登录。 */
  authUpdateCredentials: (username: string, password: string) =>
    request<{ ok: boolean; username: string }>('POST', '/api/auth/credentials', {
      username,
      password,
    }),

  authLogout: async () => {
    const out = await request<{ ok: boolean }>('POST', '/api/auth/logout')
    setToken(null)
    return out
  },

  // ----------------------------------------------------------------- rooms

  listRooms: () => request<RoomList>('GET', '/api/rooms'),

  getRoom: (id: string) => request<Room>('GET', `/api/rooms/${encodeURIComponent(id)}`),

  createRoom: (input: RoomInput) => request<Room>('POST', '/api/rooms', input),

  /** 一次批量添加多个房间（服务端一次 config.mutate 落盘一次）。 */
  createRoomsBatch: (items: RoomInput[]) =>
    request<RoomBatchOutcome>('POST', '/api/rooms/batch', { items }),

  updateRoom: (id: string, input: RoomInput) =>
    request<Room>('PUT', `/api/rooms/${encodeURIComponent(id)}`, input),

  patchRoom: (id: string, input: RoomInput) =>
    request<Room>('PATCH', `/api/rooms/${encodeURIComponent(id)}`, input),

  deleteRoom: (id: string) =>
    request<{ deleted: string }>('DELETE', `/api/rooms/${encodeURIComponent(id)}`),

  startRoom: (id: string) =>
    request<{ ok: boolean }>('POST', `/api/rooms/${encodeURIComponent(id)}/start`),

  stopRoom: (id: string) =>
    request<{ ok: boolean }>('POST', `/api/rooms/${encodeURIComponent(id)}/stop`),

  /** 只开监控（武装），不立刻开录：离线房间也能「开着监控等开播」。 */
  armRoom: (id: string) =>
    request<{ ok: boolean }>('POST', `/api/rooms/${encodeURIComponent(id)}/arm`),

  /**
   * 探测房间。
   *
   * `lite = true` 只回答「在播吗」，跳过流协议解析：开录前预检用它，
   * 否则 BIGO 这类要走 native 握手的平台会让「检查中…」白等约 10 秒。
   */
  probeRoom: (id: string, lite = false) =>
    request<ProbeResult>(
      'POST',
      `/api/rooms/${encodeURIComponent(id)}/probe${lite ? '?lite=true' : ''}`,
    ),

  /**
   * 用某平台的适配器试跑一条链接（不建房间、不落库）。
   *
   * 与 `probeRoom` 的分工：那个作用于已存在的房间，会改房间运行态；这个是
   * 「平台自检」，平台一个房间都没有时也能用，配置完 Cookie 当场验证。
   */
  /** 平台域名连通性自检：不传房间链接，只打平台自己的域名。 */
  /**
   * 读单个凭据的明文（前端眼睛按钮）。
   *
   * `getConfig()` 吐的永远是掩码 `***`，所以「核对已保存的密码」这件事
   * 只能靠这个端点：用户点某一只眼睛时才读那一个字段，不是批量导出。
   */
  readSecret: (field: string) =>
    request<{ field: string; value: string }>('POST', '/api/secret', { field }),

  platformHealth: (id: string) =>
    request<PlatformHealth>('POST', `/api/platforms/${id}/health`),
  testPlatform: (id: string, url: string) =>
    request<ProbeResult>('POST', `/api/platforms/${encodeURIComponent(id)}/test`, {
      url,
    }),

  roomSessions: (id: string) =>
    request<{ sessions: SessionRecord[] }>(
      'GET',
      `/api/rooms/${encodeURIComponent(id)}/sessions`,
    ),

  roomArtifacts: (id: string) =>
    request<{ artifacts: ArtifactRecord[] }>(
      'GET',
      `/api/rooms/${encodeURIComponent(id)}/artifacts`,
    ),

  // ------------------------------------------------------------- platforms

  listPlatforms: () => request<PlatformList>('GET', '/api/platforms'),

  // ---------------------------------------------------------------- config

  getConfig: () =>
    request<{ config: Record<string, unknown>; version: number }>('GET', '/api/config'),

  updateField: (update: FieldUpdate) =>
    request<UpdateOutcome>('PUT', '/api/config', update),

  getSettingsIa: () =>
    request<{
      groups: { name: string; segments: string[]; pages: string[] }[]
      ownership: { prefix: string; layer: string; purpose: string; reader: string }[]
      legacy: { key: string; action: string; note: string }[]
    }>('GET', '/api/settings/ia'),

  getRawConfig: () => request<string>('GET', '/api/raw-config'),

  putRawConfig: (yaml: string) =>
    request<UpdateOutcome>('PUT', '/api/raw-config', yaml),

  // ------------------------------------------------------- sessions/data

  getSession: (id: number) =>
    request<{ session: SessionRecord }>('GET', `/api/sessions/${id}`),

  listArtifacts: (room?: string, limit?: number) => {
    const qs = new URLSearchParams()
    if (room) qs.set('room', room)
    if (limit) qs.set('limit', String(limit))
    const q = qs.toString()
    return request<{ artifacts: ArtifactRecord[] }>(
      'GET',
      `/api/artifacts${q ? `?${q}` : ''}`,
    )
  },

  getArtifact: (id: string) =>
    request<{ artifact: ArtifactRecord; exists: boolean }>(
      'GET',
      `/api/artifacts/${encodeURIComponent(id)}`,
    ),

  deleteArtifact: (id: string) =>
    request<{ deleted: string }>('DELETE', `/api/artifacts/${encodeURIComponent(id)}`),

  postArtifact: (id: string) =>
    request<{ ok: boolean }>('POST', `/api/artifacts/${encodeURIComponent(id)}/post`),

  artifactDownloadUrl: (id: string) =>
    `/api/artifacts/${encodeURIComponent(id)}/download${token ? `?token=${encodeURIComponent(token)}` : ''}`,

  /** 浏览器内播放（inline + Range，可拖进度条）。 */
  artifactStreamUrl: (id: string) =>
    `/api/artifacts/${encodeURIComponent(id)}/stream${token ? `?token=${encodeURIComponent(token)}` : ''}`,

  /** 首帧缩略图（后端按 id+mtime 缓存）。 */
  artifactThumbUrl: (id: string) =>
    `/api/artifacts/${encodeURIComponent(id)}/thumb${token ? `?token=${encodeURIComponent(token)}` : ''}`,

  listTasks: () => request<{ tasks: TaskRecord[] }>('GET', '/api/tasks'),

  getTask: (id: string) =>
    request<{ task: TaskRecord }>('GET', `/api/tasks/${encodeURIComponent(id)}`),

  cancelTask: (id: string) =>
    request<{ cancelled: boolean }>('POST', `/api/tasks/${encodeURIComponent(id)}/cancel`),

  // -------------------------------------------------------------------- fs

  fsList: (path: string, hidden = false, execOnly = false) => {
    const qs = new URLSearchParams({ path })
    if (hidden) qs.set('hidden', 'true')
    if (execOnly) qs.set('exec_only', 'true')
    return request<DirListing>('GET', `/api/fs/list?${qs.toString()}`)
  },

  fsMkdir: (path: string) =>
    request<{ created: string }>('POST', '/api/fs/mkdir', { path }),

  fsRename: (from: string, to: string) =>
    request<{ path: string }>('POST', '/api/fs/rename', { from, to }),

  fsDrives: () => request<{ drives: string[] }>('GET', '/api/fs/drives'),

  /** `POST /api/fs/purge-dir`：删目录内 OS 垃圾与空目录（非索引文件保留）。 */
  fsPurgeDir: (path: string) =>
    request<{
      path: string
      junk_files: number
      removed_dirs: number
      kept_files: number
      errors: string[]
    }>('POST', '/api/fs/purge-dir', { path }),
  /** 手动清理 staging：无引用残骸 + 空目录（root 空 = 默认 staging 根）。 */
  fsCleanup: (root: string) =>
    request<{ root: string; files: number; bytes: number; empty_dirs: number; errors: string[] }>(
      'POST',
      '/api/fs/cleanup',
      { root },
    ),

  fsProbe: (root: string, rel: string) => {
    const qs = new URLSearchParams({ root, rel })
    return request<FsProbeResult>('GET', `/api/fs/probe?${qs.toString()}`)
  },

  // ----------------------------------------------------------- notifications

  listNotifications: (category?: string, unreadOnly = false) => {
    const qs = new URLSearchParams()
    if (category) qs.set('category', category)
    if (unreadOnly) qs.set('unread', 'true')
    const q = qs.toString()
    return request<{ notifications: Notification[]; unread: number }>(
      'GET',
      `/api/notifications${q ? `?${q}` : ''}`,
    )
  },

  markRead: (ids?: string[]) =>
    request<{ marked: number; unread: number }>('POST', '/api/notifications/read', {
      ids,
    }),

  clearNotifications: () =>
    request<{ ok: boolean }>('DELETE', '/api/notifications'),

  eventHistory: (after?: number, limit = 200) => {
    const qs = new URLSearchParams()
    if (after !== undefined) qs.set('after', String(after))
    qs.set('limit', String(limit))
    return request<{ events: BusEvent[]; last_seq: number; backlog: number }>(
      'GET',
      `/api/events/history?${qs.toString()}`,
    )
  },

  clearEvents: () => request<{ ok: boolean; cleared: number }>('POST', '/api/events/clear'),
}

export type Api = typeof api
