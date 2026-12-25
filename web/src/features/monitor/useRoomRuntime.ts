'use client'

// 房间运行态的唯一读入口（移植自旧 Vue 版 composables/useRoomRuntime.ts）。
//
// `stores/app.ts` 的 `rooms` 是可变 merge 结果：后端每秒推 `rooms` 增量帧，store
// 按 id 就地合并。视图如果各自写 `runtimeOf(id).state === 'Recording'`，会有三个后果：
// 1. 同一语义散落多处，后端加一个中间态（如 Resolving）就要改 N 处；
// 2. 乐观态（点了开始/停止但 SSE 还没回来的 1–2 帧）只有监控页处理，复用时会闪回；
// 3. 派生口径（已录时长 `duration_ms`、丢片 `gaps`）无处收口。

import { useCallback, useEffect, useMemo, useState } from 'react'
import { useAppStore } from '@/lib/stores/app'
import type { Room, RoomRuntime } from '@/lib/api/types'
import { lobbyStatusLabel } from '@/lib/platformMeta'

/** 本地乐观态种类。 */
type Override = 'starting' | 'stopping' | 'checking'

/** 乐观态超时（ms）：超时后无论后端状态如何都交还后端口径。 */
const OVERRIDE_TIMEOUT_MS = 20_000

/** 已进入「后端已接手」的中间/终态：出现这些就可以清 `starting`。 */
const STARTED_STATES: readonly string[] = [
  'Starting',
  'Resolving',
  'Recording',
  'Finalizing',
  'Backoff',
  'Failed',
]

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

/**
 * 房间展示名：配置名 > 有效主播名 > 历史主播名 > 频道 ID。
 *
 * 离线时平台常只回频道号（SOOP 页面 `szBjNick` 回 `golaniyule0`），直接显示
 * `host_name` 就成了英文 ID。把「主播名 == 频道号/房间 id」判成无效，回退到
 * `host_aliases` 记住的上一个主播名（历史脏值同样跳过）。
 */
export function roomDisplayName(room: Room): string {
  if (room.name) return room.name
  const tail = room.live_url.trim().replace(/\/+$/, '').split(/[/?]/).filter(Boolean).pop() ?? ''
  const isId = (s: string) => !s || s === room.id || s === tail
  const host = (room.runtime.host_name || '').trim()
  if (!isId(host)) return host
  const alias = [...(room.host_aliases ?? [])]
    .reverse()
    .map((a) => (a || '').trim())
    .find((a) => !isId(a))
  return alias || host || room.id.slice(0, 8)
}

type ShowKind = 'lobby' | 'private' | 'ticket' | 'point' | 'p2p' | 'group_show' | ''

/** 房间运行态读取与派生。 */
export function useRoomRuntime() {
  const rooms = useAppStore((s) => s.rooms)
  const byId = useMemo(() => new Map(rooms.map((r) => [r.id, r])), [rooms])
  const [overrides, setOverrides] = useState<Record<string, { kind: Override; until: number }>>({})

  const runtimeOf = useCallback(
    (id: string): RoomRuntime => byId.get(id)?.runtime ?? EMPTY_RUNTIME,
    [byId],
  )

  const stateOf = useCallback((id: string) => runtimeOf(id).state, [runtimeOf])
  const bytesOf = useCallback((id: string) => runtimeOf(id).recorder?.bytes ?? 0, [runtimeOf])
  const durationMsOf = useCallback(
    (id: string) => runtimeOf(id).recorder?.duration_ms ?? 0,
    [runtimeOf],
  )
  const gapsOf = useCallback((id: string) => runtimeOf(id).recorder?.gaps ?? 0, [runtimeOf])
  const isRecording = useCallback((id: string) => runtimeOf(id).state === 'Recording', [runtimeOf])

  const setOverride = useCallback((id: string, kind: Override) => {
    setOverrides((prev) => ({
      ...prev,
      [id]: { kind, until: Date.now() + OVERRIDE_TIMEOUT_MS },
    }))
  }, [])

  const overrideOf = useCallback(
    (id: string): Override | '' => {
      const o = overrides[id]
      if (!o || Date.now() > o.until) return ''
      // checking 不跟后端状态对账（此时后端还没开始跑）
      if (o.kind === 'checking') return o.kind
      const rt = byId.get(id)?.runtime
      if (!rt) return o.kind
      if (o.kind === 'starting') {
        // Probing 不能清：手动开录时后端第一帧就是 Probing，清了按钮会闪回。
        // 武装已生效（`armed`）也交还给 monitorText：离线时它应显示「等待开播」。
        if (STARTED_STATES.includes(rt.state) || rt.armed) return ''
        return o.kind
      }
      if (
        rt.state === 'Finalizing' ||
        ((rt.state === 'Idle' || rt.state === 'Paused') && !rt.recorder)
      ) {
        return ''
      }
      return o.kind
    },
    [overrides, byId],
  )

  const clearOverride = useCallback((id: string) => {
    setOverrides((prev) => {
      if (!(id in prev)) return prev
      const next = { ...prev }
      delete next[id]
      return next
    })
  }, [])

  /** 超时后重新渲染并清掉过期乐观态，避免后端静默时一直停在「连接中/封装中」。 */
  useEffect(() => {
    const entries = Object.entries(overrides)
    if (entries.length === 0) return
    const next = Math.min(...entries.map(([, o]) => o.until))
    const timer = window.setTimeout(() => {
      setOverrides((prev) => {
        const now = Date.now()
        let changed = false
        const out = { ...prev }
        for (const [id, o] of Object.entries(prev)) {
          if (now > o.until) {
            delete out[id]
            changed = true
          }
        }
        return changed ? out : prev
      })
    }, Math.max(50, next - Date.now() + 20))
    return () => window.clearTimeout(timer)
  }, [overrides])

  const displayNameOf = useCallback((room: Room) => roomDisplayName(room), [])

  return {
    runtimeOf,
    stateOf,
    bytesOf,
    durationMsOf,
    gapsOf,
    isRecording,
    setOverride,
    overrideOf,
    clearOverride,
    displayNameOf,
  }
}

/* ─────────────────────────────────────────────── 状态文案（纯函数） ── */

/** 在线二级形态；优先读后端 `online_kind`，旧后端回落到 `live_status`。 */
function showKind(rt: RoomRuntime): ShowKind {
  const k = String(rt.online_kind ?? '')
  if (
    k === 'lobby' ||
    k === 'private' ||
    k === 'ticket' ||
    k === 'point' ||
    k === 'p2p' ||
    k === 'group_show'
  ) {
    return k
  }
  const s = rt.live_status
  if (s === 'private' || s === 'virtual_private') return 'private'
  if (s === 'ticket' || s === 'per_minute' || s === 'point') return 'ticket'
  if (s === 'p2p') return 'p2p'
  if (s === 'group_show') return 'group_show'
  if (s === 'live') return 'lobby'
  return ''
}

function showLabel(rt: RoomRuntime, platform: string): string {
  const s = rt.live_status
  const isStrip = platform === 'stripchat'
  // Stripchat 按 refs 细分：虚拟私密、计时秀与私密秀/票务秀分开显示
  if (s === 'virtual_private') return '虚拟私密'
  if (s === 'per_minute') return '计时秀'
  const k = showKind(rt)
  if (k === 'private') return isStrip ? '私密秀' : '私秀'
  if (k === 'point') return '积分'
  if (k === 'ticket') return isStrip ? '票务秀' : '门票'
  if (k === 'p2p') return 'P2P'
  if (k === 'group_show') {
    if (isStrip) return '群组秀'
    const t = rt.room_name || ''
    if (t.includes('票务') || /ticket/i.test(t)) return '群秀·门票'
    if (t.includes('计时') || /perminute/i.test(t)) return '群秀·计时'
    return '群秀'
  }
  return ''
}

/**
 * 紧凑字节数：`14.6M` / `850K` / `1.2G`。
 *
 * 行内实时信息要和封面、两个操作按钮挤在同一行（约 190px），
 * `14.6 MB · 1:41 · 148.1 KB/s` 这种完整写法在窄屏必被截断，
 * 所以单位只留量级字母、不带 `B`。
 */
export function fmtBytesShort(n: number): string {
  if (!n) return '0'
  const units = ['', 'K', 'M', 'G', 'T']
  let v = n
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v.toFixed(i === 0 ? 0 : 1)}${units[i]}`
}

/** 紧凑速率：`148K/s` / `1.2M/s`。 */
export function fmtSpeedShort(bps: number): string {
  if (!Number.isFinite(bps) || bps <= 0) return '0/s'
  return `${fmtBytesShort(bps)}/s`
}

/**
 * 录制速率（字节/秒）。
 *
 * 用「已写字节 ÷ 已录时长」算**本场平均写入码率**：录制是顺序写盘，
 * 这个值就等于拉流速率。比按相邻帧差值估算稳得多——后端 `bytes` 在
 * FLV 轮转 / 分片切换时会回退，帧差法会算出 0 或负数。
 */
export function recorderBps(rt: RoomRuntime): number {
  const rec = rt.recorder
  if (!rec || !rec.duration_ms || !rec.bytes) return 0
  return (rec.bytes * 1000) / rec.duration_ms
}

/**
 * 房间状态：只描述上游直播事实（在线/私秀/离线/需登录…），不掺录制与监控。
 *
 * `liveMeta` 是后端词表（`/api/meta/live-statuses`），拿不到就退回「离线」。
 */
export function statusText(
  rt: RoomRuntime,
  platform: string,
  override: Override | '',
  liveMeta: Record<string, { label: string }>,
): string {
  if (override === 'checking') return '检查中…'
  const err = rt.last_error
  if (err) {
    const code = String(err.code ?? '').toUpperCase()
    if (code === 'AUTH_EXPIRED' || code.includes('AUTH') || String(err.message ?? '').includes('needLogin')) {
      return '需登录'
    }
    if (code === 'PROBE_FAILED') return '不可达'
    if (code === 'PERMISSION_DENIED') return '无权录制'
  }
  // 首轮探测还没回来：不能显示「离线」，否则每次重启都会把在播房间短暂标成离线
  if (!rt.live_status || rt.live_status === 'unknown') {
    return err ? '检测失败' : '检测中…'
  }
  const kind = showKind(rt)
  if (kind === 'lobby') return lobbyStatusLabel(platform)
  const label = showLabel(rt, platform)
  if (label) return label
  const meta = liveMeta[rt.live_status ?? '']
  if (meta) return meta.label.replace('在线·', '')
  return '离线'
}

/** 是否已开启监控（武装）。旧后端没有 `armed` 时按「有录制/连接态」推断。 */
export function isMonitored(rt: RoomRuntime): boolean {
  if (typeof rt.armed === 'boolean') return rt.armed
  const s = rt.state
  return (
    s === 'Recording' ||
    s === 'Starting' ||
    s === 'Resolving' ||
    s === 'Backoff' ||
    s === 'Finalizing'
  )
}

/** 监控状态：正在录制 / 重试中 / 等待开播 / 停止监控…（与房间状态分开）。 */
export function monitorText(
  room: Room,
  rt: RoomRuntime,
  override: Override | '',
): string {
  if (!room.enabled) return '未启用'
  // 乐观态优先：点下按钮立刻换文案，不等后端状态帧
  if (override === 'stopping') return '封装转移中…'
  if (override === 'starting') return '连接中…'
  if (rt.state === 'Recording') return '正在录制'
  if (rt.state === 'Finalizing') return '封装中…'
  if (rt.state === 'Starting' || rt.state === 'Resolving') return '连接中…'
  if (rt.state === 'Backoff') return '重试中…'
  if (rt.state === 'Paused') return '已暂停'
  if (rt.state === 'Failed') return '异常'
  if (isMonitored(rt)) return '等待开播'
  return '停止监控'
}

export function fmtDur(ms: number): string {
  if (!ms || ms < 0) return '0:00'
  const s = Math.floor(ms / 1000)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const ss = s % 60
  const p = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${p(m)}:${p(ss)}` : `${m}:${p(ss)}`
}


/**
 * 状态角标配色。
 *
 * 这是压在**封面图上**的小角标，所以用实心底 + 白字：封面图颜色不可控，
 * 浅底彩字（`bg-emerald-50 text-emerald-600`）在亮封面上会看不清。
 */
export function statusPillClass(rt: RoomRuntime, override: Override | ''): string {
  if (override === 'checking') return 'bg-amber-500/90 text-white'
  if (rt.last_error) {
    const code = String(rt.last_error.code ?? '').toUpperCase()
    if (code.includes('AUTH') || String(rt.last_error.message ?? '').includes('needLogin')) {
      return 'bg-amber-500/90 text-white'
    }
    if (code === 'PROBE_FAILED') return 'bg-slate-500/85 text-white'
  }
  if (!rt.live_status || rt.live_status === 'unknown') return 'bg-amber-500/90 text-white'
  const k = showKind(rt)
  if (k === 'lobby') return 'bg-emerald-500/90 text-white'
  if (k) return 'bg-fuchsia-500/90 text-white'
  return 'bg-slate-500/85 text-white'
}

/** 监控状态胶囊配色。 */
export function monitorPillClass(text: string, enabled: boolean): string {
  if (!enabled) return 'bg-slate-100 text-slate-500'
  if (text === '正在录制') return 'bg-red-50 text-red-600'
  if (text === '等待开播') return 'bg-blue-50 text-blue-600'
  if (text.includes('中') || text === '异常') return 'bg-amber-50 text-amber-600'
  return 'bg-slate-100 text-slate-500'
}

/**
 * 鲍鱼房间类型徽标（App 原生枚举）：0 免费（大厅）不标，其余类型带色标。
 * 与添加页（CandidatePicker）同一套配色；类型由探测链路写入运行态并落库，
 * 离线/重启后仍显示最后已知类型。
 */
const ROOM_TYPE_BADGES: Record<number, { label: string; cls: string }> = {
  1: { label: '门票', cls: 'bg-amber-500 text-white' },
  2: { label: '计时', cls: 'bg-sky-500 text-white' },
  3: { label: '密码', cls: 'bg-violet-500 text-white' },
  4: { label: '等级', cls: 'bg-rose-500 text-white' },
}

export function roomTypeBadge(roomType: number | undefined | null): { label: string; cls: string } | null {
  return ROOM_TYPE_BADGES[roomType ?? 0] ?? null
}
