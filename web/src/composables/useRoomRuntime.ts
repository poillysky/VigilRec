// 房间运行态的唯一读入口（E-03）。
//
// # 为什么需要这一层
//
// `stores/app.ts` 里 `runtimeOf(id)` 返回的是**可变 merge 结果**：后端每秒推
// `rooms` 增量帧，store 按 id 就地合并。视图如果各自写 `store.runtimeOf(id).state`
// 并在模板里散落 `=== 'Recording'` 判断，会有三个后果：
//
// 1. 同一个语义（「是否在录」）在多个视图里各写一遍，后端加一个中间态
//    （如 `Resolving`）就要改 N 处；
// 2. 乐观态（点了开始/停止但 SSE 还没回来的那 1–2 帧）只有 Monitor 页处理，
//    其它页复用时会「闪回旧状态」；
// 3. 派生口径（已录制时长按 `duration_ms`、丢片数按 `recorder.gaps`）无处收口，
//    换字段名时搜不干净。
//
// 所以这里把「运行态读取 + 乐观态对账 + 派生口径」收成一个组合式函数。
// 视图只拿结果，不直接碰 `runtimeOf`。

import { reactive } from 'vue'

import { useAppStore } from '../stores/app'
import type { Room, RoomRuntime } from '../api/types'

/** 本地乐观态种类。 */
export type Override = 'starting' | 'stopping' | 'checking'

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
/** 乐观态超时（ms）：超时后无论后端状态如何都交还后端口径。 */
export const OVERRIDE_TIMEOUT_MS = 20000

/** 已进入「后端已接手」的中间/终态：出现这些就可以清 `starting`。 */
const STARTED_STATES: readonly string[] = [
  'Starting',
  'Resolving',
  'Recording',
  'Finalizing',
  'Backoff',
  'Failed',
]

/** 房间运行态读取与派生的统一入口。 */
export function useRoomRuntime() {
  const store = useAppStore()
  const overrides = reactive<Record<string, { kind: Override; until: number }>>({})

  function runtimeOf(roomId: string): RoomRuntime {
    return store.runtimeOf(roomId)
  }

  /** 后端状态（不含乐观态）。 */
  function stateOf(roomId: string): string {
    return runtimeOf(roomId).state
  }

  /** 本次会话已写字节（未在录为 0）。 */
  function bytesOf(roomId: string): number {
    return runtimeOf(roomId).recorder?.bytes ?? 0
  }

  /** 本次会话已录时长（ms）。 */
  function durationMsOf(roomId: string): number {
    return runtimeOf(roomId).recorder?.duration_ms ?? 0
  }

  /** 丢片数（CDN 跳号）。 */
  function gapsOf(roomId: string): number {
    return runtimeOf(roomId).recorder?.gaps ?? 0
  }

  function isRecording(roomId: string): boolean {
    return runtimeOf(roomId).state === 'Recording'
  }

  function isFinalizing(roomId: string): boolean {
    return runtimeOf(roomId).state === 'Finalizing'
  }

  function setOverride(roomId: string, kind: Override): void {
    overrides[roomId] = { kind, until: Date.now() + OVERRIDE_TIMEOUT_MS }
  }

  function overrideOf(roomId: string): Override | '' {
    const o = overrides[roomId]
    if (!o) return ''
    if (Date.now() > o.until) {
      delete overrides[roomId]
      return ''
    }
    return o.kind
  }

  /// 后端状态已切换到目标态 → 清掉对应 override（watcher 与渲染时都会调）。
  function reconcileOverride(roomId: string): void {
    const o = overrides[roomId]
    if (!o) return
    // checking 是「点录制后先即时探测房间状态」的中间态，由 start() 自己切换，
    // 不跟后端状态对账（此时后端还没开始跑）。
    if (o.kind === 'checking') return
    const rt = runtimeOf(roomId)
    if (o.kind === 'starting') {
      // 注意 **Probing 不能清**：手动开录时后端第一帧就是 Probing，若此时清掉
      // 乐观态，按钮会闪回「开始录制」（Probing 不在 isConnecting 口径里），
      // 看起来就像点了没反应、要等一阵才变。
      if (STARTED_STATES.includes(rt.state)) delete overrides[roomId]
      return
    }
    // stopping：等后端进入 Finalizing（封装转移）或彻底 Idle 且未在录
    if (rt.state === 'Finalizing') delete overrides[roomId]
    else if ((rt.state === 'Idle' || rt.state === 'Paused') && !rt.recorder) {
      delete overrides[roomId]
    }
  }

  /** 展示名：优先房间名，其次有效主播名，最后历史主播名（见 [`roomDisplayName`]）。 */
  function displayNameOf(room: Room): string {
    return roomDisplayName(room)
  }

  return {
    overrides,
    runtimeOf,
    stateOf,
    bytesOf,
    durationMsOf,
    gapsOf,
    isRecording,
    isFinalizing,
    setOverride,
    overrideOf,
    reconcileOverride,
    displayNameOf,
  }
}
