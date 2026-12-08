// SSE 帧分派中心：承载不归属于业务四切片的瞬时状态。
//
// # 为什么单独一层
//
// `update-progress` 是「过程」而不是「状态切片」：它不参与四切片的版本水位，
// 也不该被 `applySnapshot` 的整体替换覆盖。放在这里由 `connectSse` 在
// `onFrame` 之前统一分派，即使上层 store 尚未接线，进度帧也不会丢。

import { reactive, readonly } from 'vue'
import type { SseFrame } from '../api/sse'

/** `update-progress` 帧载荷（对应后端 `fs_watch::UpdateProgress`）。 */
export interface UpdateProgressView {
  /** 已下载字节。 */
  downloaded: number
  /** 总字节；未知为 null。 */
  total: number | null
  /** 阶段：downloading / verifying / replacing / done。 */
  phase: string
  /** 失败原因。 */
  error: string | null
  /** 百分比；总大小未知为 null。 */
  percent: number | null
  /** 本地收到时刻（ms）。 */
  at: number
}

interface SseStoreState {
  updateProgress: UpdateProgressView | null
}

const state = reactive<SseStoreState>({
  updateProgress: null,
})

/** 只读视图，供组件消费。 */
export const sseState = readonly(state)

/** 解析一帧进度；坏帧返回 null。 */
export function frameUpdateProgress(data: string): UpdateProgressView | null {
  try {
    const p = JSON.parse(data) as {
      downloaded?: unknown
      total?: unknown
      phase?: unknown
      error?: unknown
    }
    if (typeof p.downloaded !== 'number' || typeof p.phase !== 'string') return null
    const total = typeof p.total === 'number' ? p.total : null
    return {
      downloaded: p.downloaded,
      total,
      phase: p.phase,
      error: typeof p.error === 'string' ? p.error : null,
      percent: total !== null && total > 0 ? Math.min((p.downloaded / total) * 100, 100) : null,
      at: Date.now(),
    }
  } catch {
    return null
  }
}

/**
 * 把一帧分派到本中心，返回是否由本模块消费。
 *
 * 终态帧保留在状态里（UI 据此收起进度条），下一帧非终态会覆盖。
 */
export function dispatchSseFrame(frame: SseFrame): boolean {
  if (frame.event !== 'update-progress') return false
  const progress = frameUpdateProgress(frame.data)
  if (progress) state.updateProgress = progress
  return true
}

/** 连接关闭时清空瞬时进度。 */
export function resetSseState(): void {
  state.updateProgress = null
}
