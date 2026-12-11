// Pinia store：四个切片 + 运行态（16§12.4）。
//
// # 两套版本号，绝不能混用
//
// 后端有两个独立的版本空间（`crates/httpd/src/app.rs:1356-1359` 明确写了这一点）：
//
// - **帧号** `next_frame_version()`：SSE 每发一帧自增，只用于丢弃过期帧。
// - **乐观锁号** `config.version()`：配置每次真实变更自增，`PUT /api/config`
//   与 `PATCH /api/rooms/{id}` 要把它原样回传，不符就是 409
//   `config.version_conflict`。
//
// 首连 SSE 的 `snapshot` 帧带的是**帧号**（可能是 1565），而 `GET /api/config`
// 带的是**乐观锁号**（可能是 0）。早期版本只有一个 `version` ref 同时承担两职，
// 结果是：SSE 首帧把本地 version 顶到 1565 → 用户点保存时回传 1565 → 后端
// 乐观锁号仍是 0 → 每次都 409「版本冲突」，永远存不进去。
//
// 所以这里分开两个 ref：
// - `frameVersion` 守 SSE 帧新旧（`applySnapshot` 的 `fromFrame` 分支）。
// - `configVersion` 是乐观锁号，只有 REST 通道（`/api/config`、
//   `/api/app_state`、`/api/rooms`）能推进它，`updateField` 只回传它。
//
// # 代数（generation）防旧响应覆盖
//
// 每次主动刷新都 `generation += 1`，异步响应回来时比对代数，不等就丢弃。
// 与版本号互补：版本号管「服务端状态的新旧」，代数管「本地请求的新旧」。
//
// **每个资源用独立代数**：房间/平台/配置/通知的刷新请求互不相关，共用一个
// 计数器会互相判死——启动时 SSE 的 settings 帧触发 `refreshConfig`，正好把
// 在飞的 `refreshPlatforms` 判成旧响应丢弃，平台列表就永久为空（下拉
// 「无可选项」）。`generation` 只留给 `refreshAll` 这一整批刷新用。

import { defineStore } from 'pinia'
import { computed, ref, shallowRef } from 'vue'
import { api, ApiError } from '../api/client'
import { connectSse, frameEvent, frameVersion, shouldApply } from '../api/sse'
import type {
  BusEvent,
  DiskEntry,
  LoadResponse,
  Notification,
  Platform,
  Room,
  RoomRuntime,
  StatsView,
  SystemView,
} from '../api/types'

/** 同一路径可能在多个域里各出一行（共用存储根），按 path 去重保留首次出现。 */
function dedupeDisk(rows: DiskEntry[]): DiskEntry[] {
  const seen = new Set<string>()
  const out: DiskEntry[] = []
  for (const row of rows) {
    const key = row.path.trim() || `${row.role}|${row.total}|${row.free}`
    if (seen.has(key)) continue
    seen.add(key)
    out.push(row)
  }
  return out
}

export const useAppStore = defineStore('app', () => {
  // -------------------------------------------------------------- 四切片

  const rooms = ref<Room[]>([])
  const platforms = ref<Platform[]>([])
  const settings = ref<Record<string, unknown>>({})
  const events = ref<BusEvent[]>([])

  /** SSE 帧号水位线：只用于丢弃过期帧，**不得**回传给写接口。
      （不与 `api/sse` 的 `frameVersion()` 解析函数重名。） */
  const sseFrameVersion = ref(0)
  /** 配置乐观锁号：`PUT /api/config` 要回传的版本，只有 REST 能推进。 */
  const configVersion = ref(0)
  /** `refreshAll` 这一整批刷新的代数：有更新的一批就放弃这一批。 */
  let generation = 0
  /** 单个资源的刷新代数：只被同资源的更晚请求取代。 */
  let roomsGen = 0
  let platformsGen = 0
  let configGen = 0

  const notifications = ref<Notification[]>([])
  const unread = ref(0)

  const load = shallowRef<LoadResponse | null>(null)
  const disk = ref<DiskEntry[]>([])
  const sys = shallowRef<SystemView | null>(null)
  const stats = shallowRef<StatsView | null>(null)

  const sseState = ref<'idle' | 'connecting' | 'open' | 'retrying' | 'closed'>('idle')
  const sseDetail = ref<string>('')

  const connected = computed(() => sseState.value === 'open')
  const roomById = computed(() => {
    const map = new Map<string, Room>()
    for (const r of rooms.value) map.set(r.id, r)
    return map
  })

  /** 未读数（后端是权威，这里只做显示）。 */
  const unreadCount = computed(() => unread.value)

  let stopSse: (() => void) | null = null

  // ---------------------------------------------------------------- 合并

  /**
   * 应用一份带版本的状态。
   *
   * `force` 用于「刚连上时的首帧」：那时本地 sseFrameVersion 可能是 0，但服务端也
   * 可能正好是 0（新装实例），`shouldApply(0, 0)` 会判 false 把首帧丢掉。
   */
  function applySnapshot(
    payload: {
      rooms?: unknown
      platforms?: unknown
      settings?: unknown
      events?: BusEvent[]
      config_version?: number
    },
    incomingVersion: number,
    force = false,
    fromFrame = false,
  ): void {
    if (fromFrame) {
      // 帧号空间：只挡旧帧。
      if (!force && !shouldApply(incomingVersion, sseFrameVersion.value)) return
      sseFrameVersion.value = incomingVersion
    } else {
      // 乐观锁空间：`updateField` 之后要回传这个号。
      configVersion.value = incomingVersion
    }
    // 快照载荷里的 `config_version` 是乐观锁号，**与帧号无关**：
    // SSE 首帧的外层 version 只推进 sseFrameVersion，锁号必须单独从载荷取。
    if (typeof payload.config_version === 'number') {
      configVersion.value = payload.config_version
    }
    // 房间列表只认**完整对象**（同时带 `id` 与 `live_url`）。这里的两种载荷都不是：
    // `snapshot` / `app_state` 是配置投影（无 id/runtime），SSE `rooms` 增量是
    // 实时状态（id/online/viewers，无 enabled/name）；空数组还可能是「当前无直播」
    // 而不是「没有房间」。直接赋值会把列表冲成残缺对象——SwToggle 收到 undefined、
    // 行内 name/live_url 全丢。一律交给紧随其后的 `refreshRooms()` 拉权威列表。
    if (Array.isArray(payload.rooms)) {
      const incoming = payload.rooms as Array<Record<string, unknown>>
      const isFull = (r: Record<string, unknown>): boolean =>
        typeof r.id === 'string' && typeof r.live_url === 'string'
      const full =
        incoming.length > 0 && incoming.every(isFull)
      if (full) {
        rooms.value = incoming as unknown as Room[]
      } else if (incoming.length > 0 && incoming.every((r) => typeof r.id === 'string')) {
        // 增量合并：`{id, runtime}` 形态的帧（后端每 50ms 因录制进度变化推的
        // rooms 帧就是这种——只带 id + runtime，无 live_url/name）。按 id 把
        // 字段**就地打补丁**到现有完整 room 上，这样「已录制」时长等 runtime
        // 字段能直接被这帧驱动、每秒刷新，不必依赖随后的 refreshRooms（HTTP）。
        // 只覆盖帧里真正携带的字段（浅合并 runtime），不动其它列。
        const byId = new Map(rooms.value.map((r) => [r.id, r]))
        let changed = false
        for (const inc of incoming) {
          const id = inc.id as string
          const old = byId.get(id)
          if (!old) continue // 新房间（本端还没有完整对象）：交给 refreshRooms 补全
          if ('runtime' in inc) {
            old.runtime = inc.runtime as Room['runtime']
            changed = true
          }
          if (typeof inc.enabled === 'boolean') {
            old.enabled = inc.enabled
            changed = true
          }
          if (typeof inc.name === 'string') {
            old.name = inc.name as string
            changed = true
          }
        }
        if (changed) rooms.value = rooms.value.slice()
      }
    }
    // `app_state` / SSE 首帧里的 platforms 是**配置投影**（只有 id/enabled/use_proxy/
    // has_credential/preferred_codec），不含 name/protocols/fields 这些能力矩阵字段。
    // 直接赋值会把 `/api/platforms` 拉回来的完整对象冲成残缺投影，平台卡片渲染
    // `p.name.slice(0,1)` 就抛 TypeError、整页白屏。所以按 id 合并：投影只覆盖它
    // 自己带的那几个字段，能力矩阵字段一律保留。
    if (Array.isArray(payload.platforms) && payload.platforms.length) {
      const incoming = payload.platforms as Platform[]
      // 只在已有完整对象上打补丁；矩阵里没有的 id 直接丢弃——留着就是一个
      // 没有 name/protocols 的残缺对象，渲染必炸。
      // 若当前还没有完整对象（首屏 refreshPlatforms 尚未返回），**整段跳过**：
      // 拿投影去 map 空集合只会得到空数组，把紧随其后的 refreshPlatforms 结果
      // 又冲成空，表现为下拉「无可选项」。
      if (platforms.value.length) {
        const byId = new Map(platforms.value.map((p) => [p.id, p]))
        for (const p of incoming) {
          const old = byId.get(p.id)
          if (old) byId.set(p.id, { ...old, ...p })
        }
        platforms.value = platforms.value.map((p) => byId.get(p.id)!)
      }
    }
    if (payload.settings && typeof payload.settings === 'object') {
      settings.value = payload.settings as Record<string, unknown>
    }
    if (Array.isArray(payload.events)) {
      events.value = payload.events
    }
  }

  /** 追加一条事件（去重靠 `seq`）。 */
  function pushEvent(e: BusEvent): void {
    const last = events.value[events.value.length - 1]
    if (last && e.seq <= last.seq) return
    events.value = [...events.value, e].slice(-500)
  }

  // -------------------------------------------------------------- REST

  async function refreshRooms(): Promise<void> {
    const gen = ++roomsGen
    const out = await api.listRooms()
    if (gen !== roomsGen) return
    rooms.value = out.rooms
    configVersion.value = out.version
  }

  async function refreshPlatforms(): Promise<void> {
    const gen = ++platformsGen
    const out = await api.listPlatforms()
    if (gen !== platformsGen) return
    // 能力矩阵是唯一带 name/protocols 的完整来源，落库非空才覆盖——空响应（首次
    // 竞态、后端未就绪）不要清掉已经拿到的列表，避免下拉被冲成「无可选项」。
    if (out.platforms.length) platforms.value = out.platforms
  }

  async function refreshConfig(): Promise<void> {
    const gen = ++configGen
    const out = await api.getConfig()
    if (gen !== configGen) return
    settings.value = out.config
    configVersion.value = out.version
  }

  async function refreshNotifications(): Promise<void> {
    const out = await api.listNotifications()
    notifications.value = out.notifications
    unread.value = out.unread
  }

  async function refreshSystem(): Promise<void> {
    const [l, d, sv, st] = await Promise.all([
      api.systemLoad(),
      api.systemDisk(),
      api.system(),
      api.stats(),
    ])
    load.value = l
    // 多个域共用同一目录（storage_root 为空时都回退全局 output.*）会返回重复行，
    // 界面只按「盘 + 角色」展示，这里按 path 去重，避免同一行刷 5 遍。
    disk.value = dedupeDisk(d)
    sys.value = sv
    stats.value = st
  }


  /** 标记指定通知为已读；不传 ids 表示全部已读。 */
  async function markRead(ids?: string[]): Promise<void> {
    await api.markRead(ids)
    await refreshNotifications()
  }

  /** 全部标记已读（打开通知面板时调用）。 */
  async function markAllRead(): Promise<void> {
    await markRead()
  }

  /** 清空通知（服务端 DELETE /api/notifications）。 */
  async function clearNotifications(): Promise<void> {
    await api.clearNotifications()
    notifications.value = []
    unread.value = 0
  }

  /** 清空事件流水（服务端同时清 `data/events.jsonl`）。 */
  async function clearEvents(): Promise<void> {
    await api.clearEvents()
    events.value = []
  }

  /** 拉一次完整事件历史（首帧快照只给 50 条），与 SSE 已到的条目按 seq 合并。 */
  async function refreshEvents(limit = 500): Promise<void> {
    const out = await api.eventHistory(undefined, limit)
    const merged = new Map<number, BusEvent>()
    for (const e of events.value) merged.set(e.seq, e)
    for (const e of out.events) merged.set(e.seq, e)
    events.value = [...merged.values()]
      .sort((a, b) => a.seq - b.seq)
      .slice(-limit)
  }

  /** 全量刷新（首屏与断线重连后调用）。 */
  async function refreshAll(): Promise<void> {
    const gen = ++generation
    const snap = await api.appState()
    if (gen !== generation) return
    applySnapshot(
      {
        rooms: snap.rooms,
        platforms: snap.platforms,
        settings: snap.settings,
        events: snap.events,
      },
      // `app_state` 只带乐观锁号：帧号水位线不能被 REST 推进，否则下一次
      // SSE 增量（帧号从 1 起）会被 `shouldApply` 全判成旧帧丢掉。
      snap.config_version,
      true,
    )
    // `app_state` 的 rooms 是配置投影（没有 id / runtime），列表页要完整对象。
    await refreshRooms()
    await refreshPlatforms()
    await refreshNotifications()
  }

  // --------------------------------------------------------------- SSE

  /** 建立 SSE 连接（幂等：重复调用先关旧连接）。 */
  function connect(): void {
    if (stopSse) return
    stopSse = connectSse({
      onState: (s, detail) => {
        sseState.value = s
        sseDetail.value = detail ?? ''
      },
      onFrame: (frame) => {
        if (frame.event === 'snapshot') {
          try {
            const parsed = JSON.parse(frame.data) as {
              version: number
              payload: {
                rooms: unknown
                platforms: unknown
                settings: unknown
                events: BusEvent[]
                config_version?: number
              }
            }
            applySnapshot(parsed.payload, parsed.version, true, true)
            // 首帧的 platforms 是空投影，能力矩阵必须单独拉一次；rooms 同理，
            // 快照里是配置投影（没有 id/runtime），列表要完整对象。
            void refreshPlatforms()
            void refreshRooms()
          } catch {
            // 坏帧丢弃：宁可少一帧，也不能让前端状态半新半旧。
          }
          return
        }
        if (frame.event === 'rooms' || frame.event === 'settings' || frame.event === 'platforms') {
          const v = frameVersion(frame.data)
          if (v === null) return
          try {
            const parsed = JSON.parse(frame.data) as Record<string, unknown>
            applySnapshot(parsed, v, false, true)
          } catch {
            /* 同上 */
          }
          // 房间增删只有后端知道 id，收到增量后重新拉一次完整列表。
          void refreshRooms()
          // 平台配置投影帧也要补拉一次能力矩阵（投影本身不带 name）。
          if (frame.event === 'platforms') void refreshPlatforms()
          return
        }
        if (frame.event === 'event') {
          const e = frameEvent(frame.data)
          if (e) {
            pushEvent(e)
            if (e.level !== 'debug') void refreshNotifications()
          }
          return
        }
        if (frame.event === 'fs-change') {
          // 录像文件变了：列表与系统面板都可能要更新。
          void refreshRooms()
          return
        }
        if (frame.event === 'heartbeat') {
          // 心跳只用于保活，不产生任何状态变化。
          return
        }
      },
    })
  }

  function disconnect(): void {
    stopSse?.()
    stopSse = null
    sseState.value = 'closed'
  }

  // -------------------------------------------------------------- 房间操作

  async function createRoom(input: {
    url: string
    platform?: string
    name?: string
    enabled?: boolean
    important?: boolean
    profile?: string
    cover?: string
    host_name?: string
    room_name?: string
    live_status?: string
  }): Promise<Room> {
    const room = await api.createRoom(input)
    await refreshRooms()
    return room
  }

  async function patchRoom(
    id: string,
    patch: Record<string, unknown>,
  ): Promise<void> {
    await api.patchRoom(id, patch)
    await refreshRooms()
  }

  async function deleteRoom(id: string): Promise<void> {
    await api.deleteRoom(id)
    await refreshRooms()
  }

  async function startRoom(id: string): Promise<void> {
    await api.startRoom(id)
    await refreshRooms()
  }

  async function stopRoom(id: string): Promise<void> {
    await api.stopRoom(id)
    await refreshRooms()
  }

  async function armRoom(id: string): Promise<void> {
    await api.armRoom(id)
    await refreshRooms()
  }

  async function probeRoom(
    id: string,
    lite = false,
  ): Promise<Awaited<ReturnType<typeof api.probeRoom>>> {
    const r = await api.probeRoom(id, lite)
    await refreshRooms()
    return r
  }

  /**
   * 单字段更新（走乐观锁）。
   *
   * 409 `config.version_conflict` 会**自动重试一次**：冲突的真实来源通常是
   * 另一个标签页刚改过配置，或者本页批量保存时上一次的号还没同步回来。让
   * 用户为这种事点两次「保存」没有意义——先拉最新配置，再用新号重试；第二
   * 次仍冲突才抛给调用方（说明确实有人在同一秒改同一字段）。
   */
  async function updateField(field: string, value: unknown): Promise<void> {
    for (let attempt = 0; ; attempt += 1) {
      try {
        const out = await api.updateField({ field, value, version: configVersion.value })
        configVersion.value = out.version
        await refreshConfig()
        return
      } catch (e) {
        const conflict = e instanceof ApiError && e.code === 'config.version_conflict'
        if (!conflict || attempt >= 1) {
          if (conflict) await refreshConfig()
          throw e
        }
        // 第一次冲突：同步到最新乐观锁号后重试。
        await refreshConfig()
      }
    }
  }

  /** 房间运行态（未登记时给默认值，避免模板里到处判空）。 */
  function runtimeOf(id: string): RoomRuntime {
    const r = roomById.value.get(id)
    return (
      r?.runtime ?? {
        state: 'Idle',
        live_status: 'unknown',
        host_name: '',
        room_name: '',
        cover: null,
        stream_plan: null,
        current_session: null,
        last_error: null,
        notify_enabled: true,
      }
    )
  }

  return {
    // 状态
    rooms,
    platforms,
    settings,
    events,
    notifications,
    unread,
    unreadCount,
    load,
    disk,
    sseFrameVersion,
    configVersion,
    sseState,
    sseDetail,
    connected,
    roomById,
    // 动作
    connect,
    disconnect,
    refreshAll,
    refreshRooms,
    refreshPlatforms,
    refreshConfig,
    refreshNotifications,
    markRead,
    markAllRead,
    clearNotifications,
    clearEvents,
    refreshEvents,
    refreshSystem,
    sys,
    stats,
    createRoom,
    patchRoom,
    deleteRoom,
    startRoom,
    stopRoom,
    armRoom,
    probeRoom,
    updateField,
    runtimeOf,
    applySnapshot,
    pushEvent,
  }
})
