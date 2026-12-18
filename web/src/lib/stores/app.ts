// 全局业务 store（移植自 Vue/Pinia 版，语义逐条保留）。
//
// # 两套版本号，绝不能混用
//
// - **帧号** `sseFrameVersion`：SSE 每发一帧自增，只用于丢弃过期帧。
// - **乐观锁号** `configVersion`：配置每次真实变更自增，`PUT /api/config` 与
//   `PATCH /api/rooms/{id}` 要把原样回传，不符就是 409 `config.version_conflict`。
//
// 首连 SSE 的 `snapshot` 帧带的是帧号（可能是 1565），`GET /api/config` 带的
// 是乐观锁号（可能是 0）。早期版本用一个 version 同时承担两职，结果首帧把本地
// 版本顶到 1565 → 保存时回传 1565 → 后端仍是 0 → 每次都 409，永远存不进去。
//
// # 代数（generation）防旧响应覆盖
//
// 每个资源独立代数：房间/平台/配置的刷新请求互不相关，共用一个计数器会互相
// 判死。`generation` 只留给 `refreshAll` 这一整批刷新用。

'use client'

import { create } from 'zustand'
import { api, ApiError } from '@/lib/api/client'
import { connectSse, frameEvent, frameVersion, shouldApply } from '@/lib/api/sse'
import { resetSseState } from './sse'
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
} from '@/lib/api/types'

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

interface AppState {
  // 四切片
  rooms: Room[]
  platforms: Platform[]
  /** GET /api/platforms 附带的插件源状态（版本/上次检查/更新报告）。 */
  pluginRegistry: import('@/lib/api/types').PlatformPluginRegistry | null
  settings: Record<string, unknown>
  events: BusEvent[]
  notifications: Notification[]
  unread: number

  // 系统视图
  load: LoadResponse | null
  disk: DiskEntry[]
  sys: SystemView | null
  stats: StatsView | null

  // 连接状态
  sseState: 'idle' | 'connecting' | 'open' | 'retrying' | 'closed'
  sseDetail: string

  // 版本
  sseFrameVersion: number
  configVersion: number

  // 动作
  connect: () => void
  disconnect: () => void
  refreshAll: () => Promise<void>
  refreshRooms: (ifFrameAt?: number) => Promise<void>
  refreshPlatforms: () => Promise<void>
  refreshConfig: () => Promise<void>
  refreshNotifications: () => Promise<void>
  refreshSystem: () => Promise<void>
  refreshEvents: (limit?: number) => Promise<void>
  markRead: (ids?: string[]) => Promise<void>
  markAllRead: () => Promise<void>
  clearNotifications: () => Promise<void>
  clearEvents: () => Promise<void>
  createRoom: (input: {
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
  }) => Promise<Room>
  patchRoom: (id: string, patch: Record<string, unknown>) => Promise<void>
  deleteRoom: (id: string) => Promise<void>
  startRoom: (id: string) => Promise<void>
  stopRoom: (id: string) => Promise<void>
  armRoom: (id: string) => Promise<void>
  probeRoom: (id: string, lite?: boolean) => ReturnType<typeof api.probeRoom>
  updateField: (field: string, value: unknown) => Promise<void>
  runtimeOf: (id: string) => RoomRuntime
}

/** 各资源的刷新代数：只被同资源的更晚请求取代。 */
let generation = 0
let roomsGen = 0
let platformsGen = 0
let configGen = 0
let notificationsGen = 0
let eventsGen = 0
let systemGen = 0
/** SSE 连接清理函数（幂等连接用）。 */
let stopSse: (() => void) | null = null

const EMPTY_RUNTIME: RoomRuntime = {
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

export const useAppStore = create<AppState>((set, get) => {
  /**
   * 应用一份带版本的状态。
   *
   * `force` 用于「刚连上时的首帧」：那时本地 sseFrameVersion 可能是 0，但服务端
   * 也可能正好是 0（新装实例），`shouldApply(0, 0)` 会判 false 把首帧丢掉。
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
    const cur = get()
    const next: Partial<AppState> = {}

    if (fromFrame) {
      /**
       * 帧号回退只有一种可能：服务端重启后 `next_frame_version()` 从 0 重新计。
       * 本地水位不跟着回退，后续帧会被 `shouldApply` 永久丢掉——表现就是
       * 「录制大小/时长停在某一刻不动」。回退时直接把水位拉回来。
       */
      if (incomingVersion < cur.sseFrameVersion) {
        next.sseFrameVersion = incomingVersion
      } else {
        if (!force && !shouldApply(incomingVersion, cur.sseFrameVersion)) return
        next.sseFrameVersion = incomingVersion
      }
    } else {
      next.configVersion = incomingVersion
    }
    // 快照载荷里的 config_version 是乐观锁号，与帧号无关。
    if (typeof payload.config_version === 'number') {
      next.configVersion = payload.config_version
    }

    // 房间列表只认完整对象（同时带 id 与 live_url）；否则按 id 就地打补丁。
    if (Array.isArray(payload.rooms)) {
      const incoming = payload.rooms as Array<Record<string, unknown>>
      const isFull = (r: Record<string, unknown>): boolean =>
        typeof r.id === 'string' && typeof r.live_url === 'string'
      const full = incoming.length > 0 && incoming.every(isFull)
      if (full) {
        next.rooms = incoming as unknown as Room[]
      } else if (incoming.length === 0) {
        // rooms 帧是全量运行态：空数组 = 一个房间都没有（删完了最后一个）。
        // 不清会让旧房间一直留在列表里。
        if (cur.rooms.length > 0) next.rooms = []
      } else if (incoming.every((r) => typeof r.id === 'string')) {
        const patchById = new Map<string, Record<string, unknown>>()
        for (const inc of incoming) patchById.set(inc.id as string, inc)
        let changed = false
        const patched = cur.rooms.map((room) => {
          const inc = patchById.get(room.id)
          if (!inc) return room
          const nextRoom = { ...room }
          if ('runtime' in inc) {
            nextRoom.runtime = inc.runtime as Room['runtime']
            changed = true
          }
          if (typeof inc.enabled === 'boolean') {
            nextRoom.enabled = inc.enabled
            changed = true
          }
          if (typeof inc.name === 'string') {
            nextRoom.name = inc.name
            changed = true
          }
          return nextRoom
        })
        if (changed) next.rooms = patched
      }
    }

    // platforms 是配置投影（无 name/protocols），只在已有完整对象上打补丁。
    if (Array.isArray(payload.platforms) && payload.platforms.length) {
      const incoming = payload.platforms as Platform[]
      if (cur.platforms.length) {
        const byId = new Map(cur.platforms.map((p) => [p.id, p]))
        for (const p of incoming) {
          const old = byId.get(p.id)
          if (old) byId.set(p.id, { ...old, ...p })
        }
        next.platforms = cur.platforms.map((p) => byId.get(p.id)!)
      }
    }

    if (payload.settings && typeof payload.settings === 'object') {
      next.settings = payload.settings as Record<string, unknown>
    }
    if (Array.isArray(payload.events)) {
      next.events = payload.events
    }
    set(next)
  }

  /** 追加一条事件（去重靠 seq）。 */
  function pushEvent(e: BusEvent): void {
    const events = get().events
    const last = events[events.length - 1]
    if (last && e.seq <= last.seq) return
    set({ events: [...events, e].slice(-500) })
  }

  return {
    rooms: [],
    platforms: [],
    pluginRegistry: null,
    settings: {},
    events: [],
    notifications: [],
    unread: 0,
    load: null,
    disk: [],
    sys: null,
    stats: null,
    sseState: 'idle',
    sseDetail: '',
    sseFrameVersion: 0,
    configVersion: 0,

    // ------------------------------------------------------------ REST

    refreshRooms: async (ifFrameAt) => {
      const gen = ++roomsGen
      const out = await api.listRooms()
      if (gen !== roomsGen) return
      // snapshot 首帧后那次刷新带水位：请求期间已有更新的 SSE 帧（水位前进）
      // → 这份 REST 快照是旧的，丢掉，别盖掉实时值。
      if (ifFrameAt !== undefined && get().sseFrameVersion !== ifFrameAt) return
      set({ rooms: out.rooms, configVersion: out.version })
    },

    refreshPlatforms: async () => {
      const gen = ++platformsGen
      const out = await api.listPlatforms()
      if (gen !== platformsGen) return
      // 能力矩阵是唯一带 name/protocols 的完整来源，空响应不清空已有列表。
      if (out.platforms.length) set({ platforms: out.platforms })
      set({ pluginRegistry: out.plugins ?? null })
    },

    refreshConfig: async () => {
      const gen = ++configGen
      const out = await api.getConfig()
      if (gen !== configGen) return
      set({ settings: out.config, configVersion: out.version })
    },

    refreshNotifications: async () => {
      const gen = ++notificationsGen
      const out = await api.listNotifications()
      if (gen !== notificationsGen) return
      set({ notifications: out.notifications, unread: out.unread })
    },

    refreshSystem: async () => {
      const gen = ++systemGen
      const [l, d, sv, st] = await Promise.all([
        api.systemLoad(),
        api.systemDisk(),
        api.system(),
        api.stats(),
      ])
      if (gen !== systemGen) return
      set({ load: l, disk: dedupeDisk(d), sys: sv, stats: st })
    },

    markRead: async (ids) => {
      await api.markRead(ids)
      await get().refreshNotifications()
    },

    markAllRead: async () => {
      await get().markRead()
    },

    clearNotifications: async () => {
      ++notificationsGen
      await api.clearNotifications()
      set({ notifications: [], unread: 0 })
    },

    clearEvents: async () => {
      ++eventsGen
      await api.clearEvents()
      set({ events: [] })
    },

    refreshEvents: async (limit = 500) => {
      const gen = ++eventsGen
      const out = await api.eventHistory(undefined, limit)
      if (gen !== eventsGen) return
      const merged = new Map<number, BusEvent>()
      for (const e of get().events) merged.set(e.seq, e)
      for (const e of out.events) merged.set(e.seq, e)
      set({
        events: [...merged.values()].sort((a, b) => a.seq - b.seq).slice(-limit),
      })
    },

    refreshAll: async () => {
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
        // app_state 只带乐观锁号：帧号水位线不能被 REST 推进。
        snap.config_version,
        true,
      )
      await get().refreshRooms()
      await get().refreshPlatforms()
      await get().refreshNotifications()
    },

    // ------------------------------------------------------------- SSE

    connect: () => {
      if (stopSse) return
      stopSse = connectSse({
        onState: (s, detail) => set({ sseState: s, sseDetail: detail ?? '' }),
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
              void get().refreshPlatforms()
              void get().refreshNotifications()
              // 带上刚应用的帧号：期间来了更新的帧就丢弃这份 REST，别盖掉实时值。
              void get().refreshRooms(get().sseFrameVersion)
            } catch {
              // 坏帧丢弃：宁可少一帧，也不能让状态半新半旧。
            }
            return
          }
          if (
            frame.event === 'rooms' ||
            frame.event === 'settings' ||
            frame.event === 'platforms'
          ) {
            const v = frameVersion(frame.data)
            if (v === null) return
            let hasUnknownRoom = false
            try {
              const parsed = JSON.parse(frame.data) as Record<string, unknown>
              applySnapshot(parsed, v, false, true)
              const list = Array.isArray(parsed.rooms)
                ? (parsed.rooms as Array<Record<string, unknown>>)
                : []
              if (list.length) {
                const known = new Set(get().rooms.map((r) => r.id))
                hasUnknownRoom = list.some(
                  (x) => typeof x.id === 'string' && !known.has(x.id as string),
                )
              }
            } catch {
              /* 同上 */
            }
            /**
             * `rooms` 帧已经带完整 `runtime` 增量，逐秒驱动行内进度就够了。
             * 每帧再打一次 REST 会用「请求时刻」的旧快照覆盖实时值，
             * 数字反而停住——只在本端缺房间对象（新房间）时才补拉。
             */
            if (frame.event !== 'rooms' || hasUnknownRoom) void get().refreshRooms()
            if (frame.event === 'platforms') void get().refreshPlatforms()
            return
          }
          if (frame.event === 'event') {
            const e = frameEvent(frame.data)
            if (e) {
              pushEvent(e)
              if (e.level !== 'debug') void get().refreshNotifications()
            }
            return
          }
          if (frame.event === 'fs-change') {
            void get().refreshRooms()
          }
        },
      })
    },

    disconnect: () => {
      stopSse?.()
      stopSse = null
      resetSseState()
      set({ sseState: 'closed' })
    },

    // --------------------------------------------------------- 房间操作

    createRoom: async (input) => {
      const room = await api.createRoom(input)
      await get().refreshRooms()
      return room
    },

    patchRoom: async (id, patch) => {
      await api.patchRoom(id, patch)
      await get().refreshRooms()
    },

    deleteRoom: async (id) => {
      await api.deleteRoom(id)
      await get().refreshRooms()
    },

    startRoom: async (id) => {
      await api.startRoom(id)
      await get().refreshRooms()
    },

    stopRoom: async (id) => {
      await api.stopRoom(id)
      await get().refreshRooms()
    },

    armRoom: async (id) => {
      await api.armRoom(id)
      await get().refreshRooms()
    },

    probeRoom: async (id, lite = false) => {
      const r = await api.probeRoom(id, lite)
      await get().refreshRooms()
      return r
    },

    /**
     * 单字段更新（走乐观锁）。
     *
     * 409 `config.version_conflict` 自动重试一次：冲突通常来自另一个标签页刚改过，
     * 让用户为这种事点两次「保存」没有意义。先拉最新配置再用新号重试。
     */
    updateField: async (field, value) => {
      for (let attempt = 0; ; attempt += 1) {
        try {
          const out = await api.updateField({
            field,
            value,
            version: get().configVersion,
          })
          set({ configVersion: out.version })
          await get().refreshConfig()
          return
        } catch (e) {
          const conflict = e instanceof ApiError && e.code === 'config.version_conflict'
          if (!conflict || attempt >= 1) {
            if (conflict) await get().refreshConfig()
            throw e
          }
          await get().refreshConfig()
        }
      }
    },

    runtimeOf: (id) => {
      const r = get().rooms.find((x) => x.id === id)
      return r?.runtime ?? EMPTY_RUNTIME
    },
  }
})
