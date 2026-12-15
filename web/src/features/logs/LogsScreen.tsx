'use client'

import { useMemo, useState } from 'react'
import { Pause, Play, Trash2 } from 'lucide-react'
import { useAppStore } from '@/lib/stores/app'
import { EmptyState } from '@/components/ui/EmptyState'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { notifyMessageKey } from '@/lib/i18n/notify'
import type { BusEvent, EventLevel } from '@/lib/api/types'
import { cn } from '@/lib/utils'

type Filter = 'all' | 'error' | 'warn' | 'info'

const FILTERS: Array<{ key: Filter; label: string }> = [
  { key: 'all', label: '全部' },
  { key: 'error', label: '错误' },
  { key: 'warn', label: '警告' },
  { key: 'info', label: '信息' },
]

function fmtTime(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}

function fmtDay(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getMonth() + 1)}-${p(d.getDate())}`
}

function levelColor(level: EventLevel): string {
  if (level === 'error') return 'bg-red-500'
  if (level === 'warn') return 'bg-amber-500'
  if (level === 'debug') return 'bg-slate-300'
  return 'bg-emerald-500'
}

const CATEGORY_LABELS: Record<string, string> = {
  recording: '录制',
  post: '后处理',
  storage: '存储',
  network: '网络',
  platform: '平台',
  system: '系统',
}

function roomLabel(id: string, roomNames: Map<string, string>): string {
  const name = roomNames.get(id)
  if (name) return name
  return id.length > 12 ? `房间 ${id.slice(0, 8)}…` : `房间 ${id}`
}

function eventDetail(e: BusEvent, roomNames: Map<string, string>): string {
  const d = e.detail ?? {}
  let text = ''
  if (e.message_key === 'hls.quality_downgraded') {
    const parts: string[] = []
    if (d.target) parts.push(`目标 ${d.target}`)
    if (d.actual) parts.push(`实际 ${d.actual}`)
    if (d.waited_ms) parts.push(`等待 ${d.waited_ms}ms`)
    text = parts.join(' → ')
  } else if (e.message_key === 'room.error') {
    text = d.message || d.code || ''
    if (d.message && d.code) text += `（${d.code}）`
  } else if (e.message_key === 'system.started') {
    text = d.version ? `v${d.version}` : ''
  } else {
    text = d.detail || d.message || ''
  }
  const name = e.room ? roomNames.get(e.room) : undefined
  if (name && text.startsWith(name)) {
    text = text.slice(name.length).replace(/^\s*[·:：-]\s*/, '').trim()
  }
  return text
}

/** 主页面 3：日志与通知（事件流水 + 错误通知）。 */
export function LogsScreen() {
  const events = useAppStore((s) => s.events)
  const rooms = useAppStore((s) => s.rooms)
  const notifications = useAppStore((s) => s.notifications)
  const unread = useAppStore((s) => s.unread)
  const clearEvents = useAppStore((s) => s.clearEvents)
  const clearNotifications = useAppStore((s) => s.clearNotifications)
  const markAllRead = useAppStore((s) => s.markAllRead)
  const { toast } = useOverlay()
  const [filter, setFilter] = useState<Filter>('all')
  /** 暂停时冻结当前列表，方便翻看旧日志（后端仍在推，恢复后回到最新） */
  const [unreadOnly, setUnreadOnly] = useState(false)
  const [paused, setPaused] = useState(false)
  const [frozen, setFrozen] = useState<typeof events>([])

  const roomName = useMemo(() => {
    const map = new Map<string, string>()
    for (const r of rooms) map.set(r.id, r.name || r.runtime?.room_name || r.id)
    return map
  }, [rooms])

  const errors = useMemo(
    () => notifications.filter((n) => n.event.level === 'error'),
    [notifications],
  )

  const liveList = useMemo(() => {
    const reversed = [...events].reverse()
    if (filter === 'all') return reversed
    if (filter === 'error') return reversed.filter((e) => e.level === 'error')
    if (filter === 'warn') return reversed.filter((e) => e.level === 'warn')
    return reversed.filter((e) => e.level === 'info')
  }, [events, filter])

  const frozenList = useMemo(() => {
    if (filter === 'all') return frozen
    return frozen.filter((e) => (filter === 'info' ? e.level === 'info' : e.level === filter))
  }, [frozen, filter])

  const unreadSeq = useMemo(
    () => new Set(notifications.filter((n) => !n.read).map((n) => n.event.seq)),
    [notifications],
  )
  const baseList = paused ? frozenList : liveList
  const list = unreadOnly ? baseList.filter((e) => unreadSeq.has(e.seq)) : baseList

  function togglePause(): void {
    if (!paused) setFrozen(liveList)
    setPaused((v) => !v)
  }

  async function clearAll(): Promise<void> {
    try {
      await Promise.all([clearEvents(), clearNotifications()])
      toast('已清空', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  return (
    <div className="app-hub">
      <header
        className="grid shrink-0 grid-cols-[1fr_auto_1fr] items-center gap-2 px-4 pb-2"
        style={{ paddingTop: 'calc(var(--nav-safe-top) + 8px)' }}
      >
        <span />
        <h1 className="truncate text-center text-[20px] font-normal tracking-[-0.01em] text-[var(--ink)]">
          日志与通知
        </h1>
        <div className="header-actions-pill justify-self-end">
          <button
            type="button"
            className={cn('header-icon-btn', paused && 'text-amber-500')}
            aria-label={paused ? '恢复实时' : '暂停滚动'}
            onClick={togglePause}
          >
            {paused ? <Play size={19} /> : <Pause size={19} />}
          </button>
          <button type="button" className="header-icon-btn" aria-label="清空日志" onClick={() => void clearAll()}>
            <Trash2 size={19} />
          </button>
        </div>
      </header>

      {/* 级别筛选 + 未读操作 */}
      <div className="flex shrink-0 flex-col gap-2 px-4 pb-2">
        <div className="flex w-full rounded-[10px] bg-[var(--ios-fill)] p-0.5">
          {FILTERS.map((f) => (
            <button
              key={f.key}
              type="button"
              onClick={() => setFilter(f.key)}
              className={cn(
                'flex-1 whitespace-nowrap rounded-[8px] px-2 py-1.5 text-[13px] font-medium transition-colors',
                filter === f.key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
              )}
            >
              {f.label}
            </button>
          ))}
        </div>
        <div className="flex min-w-0 items-center gap-2">
          <span className="min-w-0 flex-1 truncate text-[12px] text-[var(--mute)]">
            {list.length} 条日志{unread > 0 ? ` · ${unread} 条未读` : ''}
          </span>
          <button
            type="button"
            className={cn(
              'shrink-0 whitespace-nowrap rounded-full px-2.5 py-1 text-[12px] font-medium active:bg-[var(--ios-fill)]',
              unreadOnly ? 'bg-[#eaf3ff] text-[#007aff]' : 'text-[var(--mute)]',
            )}
            onClick={() => setUnreadOnly((v) => !v)}
          >
            只看未读
          </button>
          {unread > 0 && (
            <button
              type="button"
              className="shrink-0 whitespace-nowrap rounded-full px-2.5 py-1 text-[12px] font-medium text-[#007aff] active:bg-[var(--ios-fill)]"
              onClick={() => void markAllRead().catch(() => undefined)}
            >
              全部已读
            </button>
          )}
        </div>
      </div>

      <div className="app-hub__scroll">
        {errors.length > 0 && filter !== 'error' && (
          <div className="mb-3">
            <div className="ios-group-title">错误通知</div>
            <div className="card divide-y divide-[var(--hairline)]">
              {errors.slice(0, 5).map((n) => {
                const meta = [
                  n.event.room ? roomLabel(n.event.room, roomName) : '',
                  eventDetail(n.event, roomName),
                ]
                  .filter(Boolean)
                  .join(' · ')
                return (
                  <div key={n.event.seq} className="px-4 py-3">
                    <div className="flex items-center gap-2">
                      <span className="h-1.5 w-1.5 shrink-0 rounded-full bg-red-500" />
                      <span className="min-w-0 flex-1 truncate text-[14px] font-medium text-[var(--ink)]">
                        {notifyMessageKey(n.event.message_key) || n.event.message_key}
                      </span>
                      <span className="shrink-0 text-[11px] tabular-nums text-[var(--mute)]">
                        {fmtTime(n.event.at_ms)}
                      </span>
                    </div>
                    {meta && (
                      <div className="mt-0.5 truncate pl-3.5 text-[11px] text-[var(--mute)]">{meta}</div>
                    )}
                  </div>
                )
              })}
            </div>
          </div>
        )}

        {list.length === 0 ? (
          <EmptyState
            art="logs"
            title="暂无日志"
            hint="录制、探测、告警事件会实时出现在这里"
          />
        ) : (
          <div className="card divide-y divide-[var(--hairline)]">
            {list.slice(0, 300).map((e) => {
              const name = e.room ? roomLabel(e.room, roomName) : ''
              const detail = eventDetail(e, roomName)
              const meta = [name, detail].filter(Boolean).join(' · ')
              return (
                <div key={e.seq} className="flex items-start gap-2.5 px-4 py-2.5">
                  <span className={cn('mt-[7px] h-1.5 w-1.5 shrink-0 rounded-full', levelColor(e.level))} />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-baseline gap-2">
                      <span className="min-w-0 flex-1 truncate text-[13.5px] font-medium text-[var(--ink)]">
                        {notifyMessageKey(e.message_key) || e.message_key}
                      </span>
                      <span className="shrink-0 text-[11px] tabular-nums text-[var(--mute)]">
                        {fmtDay(e.at_ms)} {fmtTime(e.at_ms)}
                      </span>
                    </div>
                    <div className="mt-0.5 flex min-w-0 items-center gap-1.5">
                      <span className="shrink-0 rounded-[4px] bg-[var(--ios-fill)] px-1.5 py-[1px] text-[10px] leading-[15px] text-[var(--mute)]">
                        {CATEGORY_LABELS[e.category] ?? e.category}
                      </span>
                      {meta && (
                        <span className="min-w-0 flex-1 truncate text-[11px] text-[var(--mute)]">{meta}</span>
                      )}
                    </div>
                  </div>
                </div>
              )
            })}
          </div>
        )}
      </div>
    </div>
  )
}
