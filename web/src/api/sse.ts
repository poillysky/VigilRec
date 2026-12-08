// SSE 客户端（`/api/events`）。
//
// # 为什么自己实现而不是直接用 `EventSource`
//
// `EventSource` 有三个硬伤，正好都踩在本项目的协议上：
//
// 1. **无法设置请求头**：只能把 token 塞 query（后端已支持），但 `EventSource`
//    还会忽略服务端下发的自定义 `retry:` 之外的任何退避策略，重连节奏不可控。
// 2. **`Last-Event-ID` 只在浏览器内部维护**：页面刷新后丢水位线，只能整份重取。
//    自己实现可以把水位线存进 store，刷新后从断点补发。
// 3. **无法区分「网络断了」与「服务端 401」**：两者都只触发 `onerror`，而
//    前者要重连、后者要跳登录页，处理方式完全不同。
//
// 所以这里用 `fetch` + `ReadableStream` 手写解析器。SSE 帧格式很简单：
// `field: value\n` 若干行，空行结束一帧。

import type { BusEvent } from './types'
import { getToken, setToken } from './client'
import { dispatchSseFrame } from '../stores/sse'

/** 一次 SSE 帧。 */
export interface SseFrame {
  event: string
  data: string
  id?: string
}

/** 连接状态。 */
export type SseState = 'idle' | 'connecting' | 'open' | 'retrying' | 'closed'

export interface SseOptions {
  /** 只订阅这些房间（空 = 全部）。 */
  rooms?: string[]
  /** 从该 `seq` 之后补发（`Last-Event-ID`）。 */
  lastEventId?: number
  onFrame: (frame: SseFrame) => void
  onState?: (state: SseState, detail?: string) => void
}

/** 退避：3s 起，指数增长，封顶 60s（契约 §4）。 */
export function reconnectDelayMs(attempt: number): number {
  const base = 3000
  const cap = 60000
  const shift = Math.min(Math.max(attempt, 0), 5)
  return Math.min(base * 2 ** shift, cap)
}

/** 解析一帧文本（可能含多行 `data:`）。 */
export function parseFrame(raw: string): SseFrame | null {
  const frame: SseFrame = { event: 'message', data: '' }
  const dataLines: string[] = []
  let seen = false
  for (const line of raw.split('\n')) {
    if (!line) continue
    if (line.startsWith(':')) continue // 注释/心跳
    const idx = line.indexOf(':')
    const field = idx === -1 ? line : line.slice(0, idx)
    let value = idx === -1 ? '' : line.slice(idx + 1)
    if (value.startsWith(' ')) value = value.slice(1)
    seen = true
    switch (field) {
      case 'event':
        frame.event = value
        break
      case 'data':
        dataLines.push(value)
        break
      case 'id':
        frame.id = value
        break
      default:
        // `retry:` 与未知字段：这里不用（退避自己算），忽略但不报错。
        break
    }
  }
  if (!seen) return null
  frame.data = dataLines.join('\n')
  return frame
}

/** 增量帧的版本合并规则（契约 §4）：`incoming.version <= local.version` 丢弃。 */
export function shouldApply(incoming: number, local: number): boolean {
  return incoming > local
}

/** 从 `snapshot` / `rooms` / `settings` 帧里取版本号。 */
export function frameVersion(data: string): number | null {
  try {
    const parsed = JSON.parse(data) as { version?: number }
    return typeof parsed.version === 'number' ? parsed.version : null
  } catch {
    return null
  }
}

/** 从 `event` 帧里取 `BusEvent`。 */
export function frameEvent(data: string): BusEvent | null {
  try {
    const parsed = JSON.parse(data) as BusEvent
    return typeof parsed.seq === 'number' ? parsed : null
  } catch {
    return null
  }
}

/**
 * 建立一个可重连的 SSE 连接。
 *
 * 返回 `close()`：调用后不再重连。**重连由本函数负责**，调用方只管消费帧。
 */
export function connectSse(opts: SseOptions): () => void {
  let closed = false
  let attempt = 0
  let controller: AbortController | null = null
  let cursor = opts.lastEventId

  const setState = (s: SseState, detail?: string) => opts.onState?.(s, detail)

  const buildUrl = (): string => {
    const qs = new URLSearchParams()
    const token = getToken()
    if (token) qs.set('token', token)
    if (opts.rooms && opts.rooms.length) qs.set('rooms', opts.rooms.join(','))
    const q = qs.toString()
    return `/api/events${q ? `?${q}` : ''}`
  }

  const run = async (): Promise<void> => {
    if (closed) return
    setState(attempt === 0 ? 'connecting' : 'retrying')
    controller = new AbortController()
    const headers: Record<string, string> = { Accept: 'text/event-stream' }
    const token = getToken()
    if (token) headers.Authorization = `Bearer ${token}`
    if (cursor !== undefined) headers['Last-Event-ID'] = String(cursor)

    try {
      const resp = await fetch(buildUrl(), {
        headers,
        signal: controller.signal,
        cache: 'no-store',
      })
      if (!resp.ok) {
        // 401：token 失效/未就位。清 token 并跳登录页（与 REST 客户端同一套处理），
        // 只标记 closed 不跳的话会卡在业务页看着一片 401 却永远连不上。
        if (resp.status === 401) {
          setState('closed', 'unauthorized')
          setToken(null)
          if (
            typeof window !== 'undefined' &&
            !window.location.hash.startsWith('#/login')
          ) {
            const here = window.location.hash.replace(/^#/, '') || '/monitor'
            window.location.hash = `#/login?redirect=${encodeURIComponent(here)}`
          }
          return
        }
        throw new Error(`HTTP ${resp.status}`)
      }
      if (!resp.body) throw new Error('响应无 body')
      setState('open')
      attempt = 0

      const reader = resp.body.getReader()
      const decoder = new TextDecoder()
      let buf = ''
      for (;;) {
        const { value, done } = await reader.read()
        if (done) break
        buf += decoder.decode(value, { stream: true })
        // 帧以空行分隔；`\r\n` 归一成 `\n` 才能正确切分。
        buf = buf.replace(/\r\n/g, '\n')
        let sep = buf.indexOf('\n\n')
        while (sep !== -1) {
          const raw = buf.slice(0, sep)
          buf = buf.slice(sep + 2)
          const frame = parseFrame(raw)
          if (frame) {
            if (frame.id !== undefined) {
              const n = Number(frame.id)
              if (Number.isFinite(n)) cursor = n
            }
            // update-progress 由 stores/sse.ts 统一分派，不进业务四切片。
            dispatchSseFrame(frame)
            opts.onFrame(frame)
          }
          sep = buf.indexOf('\n\n')
        }
      }
      // 流正常结束（服务端关闭）：按断线处理，走退避重连。
      throw new Error('stream ended')
    } catch (e) {
      if (closed || (e instanceof DOMException && e.name === 'AbortError')) return
      setState('retrying', e instanceof Error ? e.message : String(e))
    }

    if (closed) return
    attempt += 1
    const delay = reconnectDelayMs(attempt - 1)
    setTimeout(() => {
      void run()
    }, delay)
  }

  void run()

  return () => {
    closed = true
    controller?.abort()
    setState('closed')
  }
}
