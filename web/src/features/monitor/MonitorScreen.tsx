'use client'

import {
  Fragment,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import { AlertTriangle, ArrowDown, ExternalLink, Plus, Star, Trash2 } from 'lucide-react'
import { api } from '@/lib/api/client'
import { coverUrl } from '@/lib/api/cover'
import type {
  AddModel,
  CandidateRoom,
  Room,
  SelectorOption,
  SelectorSpec,
} from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { AppPush } from '@/components/ui/AppPush'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { SelectField } from '@/components/ui/SelectField'
import { SwToggle } from '@/components/ui/SwToggle'
import { SmartCover } from '@/components/ui/SmartCover'
import { EmptyState } from '@/components/ui/EmptyState'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { useTabNavigation, type TabRoute } from '@/shell'
import { makeHref, markBack } from '@/shell/nav/urlNav'
import { usePageHistory, useTabLocation, useTabUrlSync } from '@/shell/nav/useTabHistory'
import {
  PLATFORM_CATEGORY_LABELS,
  PLATFORM_CATEGORY_ORDER,
  platformCategoryOf,
  platformRank,
  type PlatformCategoryKey,
} from '@/lib/platformMeta'
import { CandidatePickerPage, type PickerMode } from './CandidatePicker'
import { errLabel } from '@/lib/errorMeta'
import {
  fmtBytesShort,
  fmtSpeedShort,
  monitorPillClass,
  fmtDur,
  isMonitored,
  monitorText,
  recorderBps,
  roomDisplayName,
  roomTypeBadge,
  statusPillClass,
  statusText,
  useRoomRuntime,
} from './useRoomRuntime'
import { cn } from '@/lib/utils'
import { isFullBleedLogo, platformLogo, platformLogoWidth } from '@/lib/platformMeta'

const MONITOR_TAB: TabRoute = '/monitor'
const MONITOR_ROOT_HREF = makeHref(MONITOR_TAB)

type Stack = { kind: 'hub' } | { kind: 'add' } | { kind: 'edit'; roomId: string | null }

function stackHref(s: Stack): string {
  if (s.kind === 'hub') return MONITOR_ROOT_HREF
  if (s.kind === 'add') return makeHref(MONITOR_TAB, ['add'])
  return makeHref(MONITOR_TAB, ['edit', s.roomId ?? 'new'])
}

interface LiveMeta {
  label: string
  color?: string
}

export function MonitorScreen() {
  const [stack, setStack] = useState<Stack>({ kind: 'hub' })
  const rooms = useAppStore((s) => s.rooms)

  const href = stackHref(stack)

  useTabUrlSync(MONITOR_TAB, href)
  useTabLocation(MONITOR_TAB, (route) => {
    const [head, id] = route.segments
    if (head === 'add') setStack({ kind: 'add' })
    else if (head === 'edit') setStack({ kind: 'edit', roomId: id && id !== 'new' ? id : null })
    else setStack({ kind: 'hub' })
  })
  const history = usePageHistory(MONITOR_TAB, MONITOR_ROOT_HREF, () => setStack({ kind: 'hub' }))

  function go(next: Stack): void {
    setStack(next)
    history.push(stackHref(next))
  }

  if (stack.kind === 'add') {
    return <AddRoomScreen onBack={() => history.back()} />
  }

  if (stack.kind === 'edit') {
    const room = stack.roomId ? (rooms.find((r) => r.id === stack.roomId) ?? null) : null
    // 深链/刷新进入时 rooms 可能还没拉到：等拿到实体再挂 RoomEditor，避免拿空值初始化后被保存覆盖。
    if (stack.roomId && !room) return <div className="app-hub" />
    return <RoomEditor key={room?.id ?? 'new'} room={room} onBack={() => history.back()} />
  }

  return <MonitorHub onOpen={(id) => go({ kind: 'edit', roomId: id })} onAdd={() => go({ kind: 'add' })} />
}

/* ───────────────────────────────────────────────────────────── 列表 ── */

function MonitorHub({ onOpen, onAdd }: { onOpen: (id: string) => void; onAdd: () => void }) {
  const rooms = useAppStore((s) => s.rooms)
  const platforms = useAppStore((s) => s.platforms)
  const patchRoom = useAppStore((s) => s.patchRoom)
  const startRoom = useAppStore((s) => s.startRoom)
  const stopRoom = useAppStore((s) => s.stopRoom)
  const deleteRoom = useAppStore((s) => s.deleteRoom)
  const refreshRooms = useAppStore((s) => s.refreshRooms)
  const { toast } = useOverlay()
  const { tabReselect } = useTabNavigation()
  const rt = useRoomRuntime()

  const [liveMeta, setLiveMeta] = useState<Record<string, LiveMeta>>({})
  const [filterPlatform, setFilterPlatform] = useState('')
  const [delTarget, setDelTarget] = useState<Room | null>(null)
  const [delBusy, setDelBusy] = useState(false)
  const [starBusyId, setStarBusyId] = useState('')
  const [swipedId, setSwipedId] = useState<string | null>(null)
  const swipeRef = useRef<{ id: string; x: number; y: number; dragged: boolean } | null>(null)
  const skipClickRef = useRef(false)

  /** 房间行左滑：内容整体左移 56px，露出后面的删除按钮；平时删除按钮不显示。 */
  function onRowPointerDown(e: ReactPointerEvent<HTMLDivElement>, id: string) {
    if (swipedId && swipedId !== id) setSwipedId(null)
    if (e.pointerType === 'mouse' && e.button !== 0) return
    swipeRef.current = { id, x: e.clientX, y: e.clientY, dragged: false }
  }
  function onRowPointerMove(e: ReactPointerEvent<HTMLDivElement>) {
    const s = swipeRef.current
    if (!s) return
    const dx = e.clientX - s.x
    const dy = e.clientY - s.y
    if (!s.dragged) {
      if (Math.abs(dx) < 10 || Math.abs(dx) < Math.abs(dy)) return
      s.dragged = true
      e.currentTarget.setPointerCapture(e.pointerId)
    }
    if (dx < -30) setSwipedId(s.id)
    else if (dx > 30) setSwipedId((cur) => (cur === s.id ? null : cur))
  }
  function onRowPointerEnd() {
    if (swipeRef.current?.dragged) {
      skipClickRef.current = true
      window.setTimeout(() => {
        skipClickRef.current = false
      }, 0)
    }
    swipeRef.current = null
  }

  useEffect(() => {
    void api
      .liveStatuses()
      .then((r) => setLiveMeta(Object.fromEntries(r.items.map((i) => [i.value, i]))))
      .catch(() => undefined)
  }, [])

  /**
   * 断线兜底：与旧版一致，15s 拉一次权威列表。
   * 实时刷新由 SSE `rooms` 帧驱动，这里只防「帧长时间没到」。
   */
  useEffect(() => {
    const id = window.setInterval(() => {
      // 带上当前 SSE 帧水位：请求期间若已收到更新帧，这份旧 REST 快照会被丢弃，
      // 避免 15s 兜底把刚到的实时进度盖回去。
      void refreshRooms(useAppStore.getState().sseFrameVersion).catch(() => undefined)
    }, 15000)
    return () => window.clearInterval(id)
  }, [refreshRooms])

  /** 筛选选项只取当前房间里真正出现过的平台，不预设全量平台矩阵 */
  const filterOptions = useMemo(() => {
    const seen = new Set<string>()
    for (const r of rooms) seen.add(r.platform)
    return [
      { value: '', label: '全部平台' },
      ...[...seen]
        .sort((a, b) => platformRank(a) - platformRank(b))
        .map((id) => ({
          value: id,
          label: platforms.find((p) => p.id === id)?.name || id,
        })),
    ]
  }, [rooms, platforms])

  /** 选中的平台被删空后自动回到「全部平台」，避免筛出空列表 */
  const activeFilter = filterOptions.some((o) => o.value === filterPlatform) ? filterPlatform : ''

  useEffect(() => {
    if (filterPlatform && !filterOptions.some((o) => o.value === filterPlatform)) {
      /* eslint-disable-next-line react-hooks/set-state-in-effect */
      setFilterPlatform('')
    }
  }, [filterPlatform, filterOptions])

  const filtered = useMemo(
    () => (activeFilter ? rooms.filter((r) => r.platform === activeFilter) : rooms),
    [activeFilter, rooms],
  )

  /** 顶栏左边的「当前下载总速度」：只在录（state === 'Recording'）房间速率之和。 */
  const totalDownloadBps = useMemo(
    () =>
      rooms.reduce(
        (sum, room) => sum + (room.runtime.state === 'Recording' ? recorderBps(room.runtime) : 0),
        0,
      ),
    [rooms],
  )

  async function guard(fn: () => Promise<void>, okMsg?: string): Promise<void> {
    try {
      await fn()
      if (okMsg) toast(okMsg, 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  return (
    <div className="app-hub relative">
      <header className="app-page-head">
        <div className="app-page-head__side">
          <p className="app-page-sub" title="当前下载总速度">
            <ArrowDown size={11} />
            <span className="truncate">{fmtSpeedShort(totalDownloadBps)}</span>
          </p>
        </div>
        <h1 className="app-page-title">监控列表</h1>
        <div className="app-page-head__side app-page-head__side--right">
          <div className="header-actions-pill shrink-0">
            <div className="header-select shrink-0">
              <SelectField
                value={activeFilter}
                options={filterOptions}
                title="筛选平台"
                onChange={(v) => {
                  setFilterPlatform(v)
                  setSwipedId(null)
                }}
                className="w-auto min-h-[28px] gap-1 rounded-full px-2 text-[11.5px]"
              />
            </div>
          </div>
        </div>
      </header>

      <div className="app-hub__scroll !pb-20" key={tabReselect}>

        {/* 房间表 */}
        {filtered.length === 0 ? (
          <div className="flex min-h-full items-center justify-center">
            <EmptyState
              art="tv"
              title={rooms.length ? '该平台下暂无房间' : '还没有直播间'}
              hint={rooms.length ? '换个平台筛选看看' : '点右下角「+」添加直播间'}
            />
          </div>
        ) : (
          <div className="card divide-y divide-[var(--hairline)]">
            {filtered.map((room) => {
              const r = rt.runtimeOf(room.id)
              const ov = rt.overrideOf(room.id)
              const monitored = isMonitored(r)
              const rec = r.state === 'Recording'
              const gaps = r.recorder?.gaps ?? 0
              const cover = coverUrl(r.cover, room.platform)
              const name = roomDisplayName(room)
              const st = statusText(r, room.platform, ov, liveMeta)
              const mt = monitorText(room, r, ov)
              const tb = roomTypeBadge(r.room_type)
              const err = errLabel(r)
              const platformName = platforms.find((p) => p.id === room.platform)?.name || room.platform
              const logo = platformLogo(room.platform)

              return (
                <div key={room.id} className="relative overflow-hidden">
                  <button
                    type="button"
                    tabIndex={swipedId === room.id ? 0 : -1}
                    aria-hidden={swipedId !== room.id}
                    className="absolute inset-y-0 right-0 flex w-14 items-center justify-center bg-red-500 text-white"
                    aria-label="删除"
                    onClick={() => {
                      setSwipedId(null)
                      setDelTarget(room)
                    }}
                  >
                    <Trash2 size={15} />
                  </button>
                  <div
                    className="relative z-10 flex touch-pan-y items-center gap-2 bg-[var(--ios-cell)] px-3.5 py-2 transition-transform duration-200"
                    style={{ transform: swipedId === room.id ? 'translateX(-56px)' : 'translateX(0)' }}
                    onPointerDown={(e) => onRowPointerDown(e, room.id)}
                    onPointerMove={onRowPointerMove}
                    onPointerUp={onRowPointerEnd}
                    onPointerCancel={onRowPointerEnd}
                  >
                  {logo ? (
                    <span
                      className={cn(
                        'flex h-10 shrink-0 items-center justify-center overflow-hidden rounded-[9px]',
                        platformLogoWidth(room.platform, true),
                      )}
                    >
                      <img
                        src={logo}
                        alt=""
                        className={cn(
                          'h-full w-full rounded-[9px]',
                          isFullBleedLogo(room.platform) ? 'object-cover' : 'object-contain',
                        )}
                      />
                    </span>
                  ) : (
                    <span className="inline-flex shrink-0 items-center rounded-full bg-[var(--ios-fill)] px-1.5 py-[1px] text-[10px] font-medium text-[var(--mute)]">
                      {platformName}
                    </span>
                  )}

                  {/* 封面角标：底部状态文案 + 右上重要星标，都不占行内宽度 */}
                  <span className="relative shrink-0">
                    {cover ? (
                      <SmartCover
                        src={cover}
                        referrerPolicy="no-referrer"
                        className={cn(
                          'h-12 w-12 rounded-[12px] bg-[var(--ios-fill)] object-cover',
                          !room.enabled && 'grayscale',
                        )}
                      />
                    ) : (
                      <span className="flex h-12 w-12 items-center justify-center rounded-[12px] bg-[var(--ios-fill)] text-[16px] font-semibold text-[var(--mute)]">
                        {name.slice(0, 1)}
                      </span>
                    )}
                    <span
                      className={cn(
                        'absolute inset-x-0 bottom-0 truncate rounded-b-[12px] px-0.5 text-center text-[9px] font-medium leading-[13px]',
                        tb ? tb.cls : statusPillClass(r, ov),
                      )}
                      title={st}
                    >
                      {tb ? tb.label : st}
                    </span>
                    <button
                      type="button"
                      className={cn(
                        'absolute -right-1.5 -top-1.5 flex h-[18px] w-[18px] items-center justify-center rounded-full bg-white shadow-[0_1px_3px_rgba(0,0,0,0.2)]',
                        room.important ? 'text-amber-400' : 'text-[var(--mute)]',
                      )}
                      aria-label={room.important ? '取消重要' : '标记重要'}
                      disabled={starBusyId === room.id}
                      onClick={() => {
                        if (starBusyId === room.id) return
                        setStarBusyId(room.id)
                        void guard(
                          () => patchRoom(room.id, { important: !room.important }),
                        ).finally(() => setStarBusyId(''))
                      }}
                    >
                      <Star size={11} className={room.important ? 'fill-amber-400' : ''} />
                    </button>
                  </span>

                  <button
                    type="button"
                    className="min-w-0 flex-1 text-left"
                    onClick={() => {
                      if (skipClickRef.current) {
                        skipClickRef.current = false
                        return
                      }
                      if (swipedId === room.id) {
                        setSwipedId(null)
                        return
                      }
                      onOpen(room.id)
                    }}
                  >
                    {/* 第一行：名称 + 监控态（房间类型已并入封面底部角标） */}
                    <div className="flex min-w-0 items-center gap-1">
                      <span className="min-w-0 shrink truncate text-[15px] font-semibold leading-[18px] tracking-[-0.01em] text-[var(--ink)]">
                        {name}
                      </span>
                      <span
                        className={cn(
                          'inline-flex shrink-0 items-center rounded-full px-1.5 py-[1px] text-[10px] font-medium',
                          monitorPillClass(mt, room.enabled),
                        )}
                      >
                        {mt}
                      </span>
                      {err && (
                        <span
                          className="shrink-0 text-[10px] text-red-500"
                          title={r.last_error ? `${r.last_error.code}${r.last_error.message ? ` · ${r.last_error.message}` : ''}` : undefined}
                        >
                          {err}
                        </span>
                      )}
                    </div>

                    {/* 第二行：直播间标题 */}
                    <div className="mt-0.5 flex min-w-0 items-center gap-1">
                      <span className="min-w-0 flex-1 truncate text-[11px] leading-[14px] text-[var(--mute)]">
                        {r.room_name || '—'}
                      </span>
                    </div>

                    {/* 第三行：实时信息常驻占位（未录制显示「—」），行高不跳 */}
                    <div className="mt-0.5 flex min-w-0 items-center gap-1">
                      <span className="min-w-0 flex-1 truncate text-[10.5px] leading-[13px] tabular-nums text-[var(--mute)]">
                        {rec && r.recorder
                          ? `${fmtBytesShort(r.recorder.bytes || 0)} · ${fmtDur(r.recorder.duration_ms || 0)}${
                              recorderBps(r) > 0 ? ` · ${fmtSpeedShort(recorderBps(r))}` : ''
                            }`
                          : '—'}
                      </span>
                      {rec && gaps > 0 && (
                        <span
                          className="inline-flex shrink-0 items-center gap-0.5 font-mono text-[10px] text-amber-500"
                          title={`已丢 ${gaps} 片（CDN 跳号）`}
                        >
                          <AlertTriangle size={10} />
                          {gaps}
                        </span>
                      )}
                    </div>
                  </button>

                  <span className="ml-auto flex shrink-0 items-center">
                    <button
                      type="button"
                      className="list-icon-btn"
                      aria-label={monitored ? '停止监控' : '开启监控'}
                      disabled={!room.enabled || ov === 'starting' || ov === 'stopping'}
                      onClick={() =>
                        void guard(async () => {
                          if (monitored) {
                            // 乐观态：点下立刻显示「停止中…」，不等后端 Finalizing
                            rt.setOverride(room.id, 'stopping')
                            try {
                              await stopRoom(room.id)
                              toast('已请求停止录制', 'success')
                            } catch (e) {
                              rt.clearOverride(room.id)
                              throw e
                            }
                          } else {
                            // 同样先落「连接中…」，避免点了没反应
                            rt.setOverride(room.id, 'starting')
                            try {
                              await startRoom(room.id)
                              toast('已开始监控', 'success')
                            } catch (e) {
                              rt.clearOverride(room.id)
                              throw e
                            }
                          }
                        })
                      }
                    >
                      {monitored ? (
                        <span className="block h-4 w-4 rounded-[3px] bg-red-500" />
                      ) : (
                        <span className="block h-0 w-0 border-y-[8px] border-l-[12px] border-y-transparent border-l-emerald-600" />
                      )}
                    </button>
                  </span>
                  </div>
                </div>
              )
            })}
          </div>
        )}
      </div>

      {/* 右下角悬浮添加按钮：避开底栏，只在本 Tab 内生效 */}
      <button
        type="button"
        onClick={onAdd}
        aria-label="添加直播间"
        className="app-fab"
      >
        <Plus size={26} strokeWidth={2.4} />
      </button>

      <AppCenterModal
        open={delTarget !== null}
        title="删除房间"
        onClose={() => {
          if (!delBusy) setDelTarget(null)
        }}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              disabled={delBusy}
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)] disabled:opacity-50"
              onClick={() => setDelTarget(null)}
            >
              取消
            </button>
            <button
              type="button"
              disabled={delBusy}
              className="h-11 flex-1 rounded-[10px] bg-red-500 text-[16px] font-semibold text-white disabled:opacity-50"
              onClick={() => {
                if (!delTarget || delBusy) return
                const target = delTarget
                setDelBusy(true)
                void guard(async () => {
                  await deleteRoom(target.id)
                  setDelTarget(null)
                }, '已删除').finally(() => setDelBusy(false))
              }}
            >
              {delBusy ? '删除中…' : '删除'}
            </button>
          </div>
        }
      >
        <p className="text-[15px] text-[var(--ink)]">
          将从配置中移除「{delTarget ? roomDisplayName(delTarget) : ''}」。已录制的会话与成品不会被删除。
        </p>
      </AppCenterModal>
    </div>
  )
}

/* ───────────────────────────────────────────────────── 添加直播间 ── */

/** 从顶栏「+」进入的添加页：平台/筛选能力全部由后端 add-model 下发。 */
function AddRoomScreen({ onBack }: { onBack: () => void }) {
  const platforms = useAppStore((s) => s.platforms)
  const refreshRooms = useAppStore((s) => s.refreshRooms)
  const { toast } = useOverlay()

  const [category, setCategory] = useState<PlatformCategoryKey>('domestic')
  /** 平台选择：空 = 跟随默认（国内第一个），避免用 effect 回填 */
  const [platformPick, setPlatformPick] = useState('')
  const [addModel, setAddModel] = useState<AddModel | null>(null)
  const [selectorValues, setSelectorValues] = useState<Record<string, string>>({})
  const [dynamicOptions, setDynamicOptions] = useState<Record<string, SelectorOption[]>>({})
  const [modelLoading, setModelLoading] = useState(false)
  /** 方式一：单行输入（一次只加一行） */
  const [line, setLine] = useState('')
  const [creating, setCreating] = useState(false)
  const [picker, setPicker] = useState<{ mode: PickerMode; query: string } | null>(null)

  const platform = useMemo(() => {
    if (platformPick) return platformPick
    return platforms.find((p) => p.kind !== 'transport' && platformCategoryOf(p) === 'domestic')?.id ?? ''
  }, [platformPick, platforms])

  // 选平台 → 拉统一添加模型，动态选项源随后加载
  useEffect(() => {
    if (!platform) {
      /* eslint-disable-next-line react-hooks/set-state-in-effect */
      setAddModel(null)
      setSelectorValues({})
      setDynamicOptions({})
      return
    }
    let cancelled = false
    setModelLoading(true)
    setAddModel(null)
    setDynamicOptions({})
    setSelectorValues({})
    void (async () => {
      try {
        const model = await api.getAddModel(platform)
        if (cancelled) return
        setAddModel(model)
        const init: Record<string, string> = {}
        for (const s of model.candidate?.selectors ?? []) init[s.key] = s.default
        setSelectorValues(init)
        for (const s of model.candidate?.selectors ?? []) {
          if (s.options.type !== 'dynamic') continue
          const source = s.options.source
          try {
            const r = await api.getAddOptions(platform, source)
            if (cancelled) return
            setDynamicOptions((prev) => ({ ...prev, [source]: r.options }))
            // 动态选项没有静态默认值：必选项补齐首个可用值（级联取第一个叶子）。
            setSelectorValues((prev) => {
              if (prev[s.key]) return prev
              let nextVal = ''
              if (s.kind === 'cascade') {
                const leaf = r.options.find((o) => o.parent) ?? r.options[0]
                nextVal = leaf?.value ?? ''
              } else if (s.required) {
                nextVal = r.options[0]?.value ?? ''
              }
              return nextVal ? { ...prev, [s.key]: nextVal } : prev
            })
          } catch (e) {
            if (!cancelled) toast((e as Error).message, 'error')
          }
        }
      } catch (e) {
        if (!cancelled) toast((e as Error).message, 'error')
      } finally {
        if (!cancelled) setModelLoading(false)
      }
    })()
    return () => {
      cancelled = true
    }
  }, [platform, toast])

  const platformOptions = useMemo(
    () =>
      platforms
        .filter((p) => p.kind !== 'transport' && platformCategoryOf(p) === category)
        .sort((a, b) => platformRank(a.id) - platformRank(b.id))
        .map((p) => ({ value: p.id, label: p.name || p.id })),
    [platforms, category],
  )

  // 排序在候选列表页展示；添加页只保留筛选维度，避免在列表外选排序。
  const selectors = useMemo(
    () => (addModel?.candidate?.selectors ?? []).filter((s) => s.key !== 'sort'),
    [addModel],
  )

  function optionsOf(s: SelectorSpec): SelectorOption[] {
    if (s.options.type === 'static') return s.options.options
    return dynamicOptions[s.options.source] ?? []
  }

  const missingRequired = selectors.some((s) => s.required && !(selectorValues[s.key] ?? ''))

  function openSearch(): void {
    const q = line.trim()
    if (!q) {
      toast('请输入主播 ID 或主播名字', 'warn')
      return
    }
    if (!addModel || missingRequired) {
      toast('请先选择完整筛选条件', 'warn')
      return
    }
    setPicker({ mode: 'search', query: q })
  }

  function openBrowse(): void {
    if (!addModel?.candidate) return
    if (missingRequired) {
      toast('请先选择完整筛选条件', 'warn')
      return
    }
    setPicker({ mode: 'browse', query: '' })
  }

  /** 候选确认 → 一次批量建房间（整批只落盘一次 config）。 */
  const addSelected = useCallback(
    async (items: CandidateRoom[]): Promise<void> => {
      setCreating(true)
      try {
        const out = await api.createRoomsBatch(
          items.map((it) => ({
            platform: it.platform || platform || undefined,
            url: it.url,
            name: undefined,
            cover: it.cover ?? undefined,
            host_name: it.name || undefined,
            room_name: it.title || undefined,
            live_status: it.online ? 'live' : 'offline',
          })),
        )
        const ok = out.rooms.length
        const fail = out.errors.length
        setCreating(false)
        setPicker(null)
        setLine('')
        if (ok && !fail) toast(`已添加 ${ok} 个房间`, 'success')
        else if (ok && fail) toast(`成功 ${ok} 个，失败 ${fail} 个：${out.errors[0].message}`, 'warn')
        else if (fail) toast(`添加失败：${out.errors[0].message}`, 'error')
        else toast('添加失败', 'error')
        // 先跳回列表再后台刷新：等 refreshRooms 的网络往返会让页面停在添加页。
        if (ok) onBack()
        void refreshRooms().catch(() => undefined)
      } catch (e) {
        setCreating(false)
        toast(`添加失败：${(e as Error).message}`, 'error')
      }
    },
    [platform, refreshRooms, toast, onBack],
  )

  function closePicker(): void {
    markBack()
    setPicker(null)
  }

  if (picker && addModel) {
    const activePlatform = platforms.find((p) => p.id === platform)
    return (
      <CandidatePickerPage
        platform={platform}
        addModel={addModel}
        selectors={selectorValues}
        roomTypes={activePlatform?.room_types ?? []}
        mode={picker.mode}
        initialQuery={picker.query}
        onBack={closePicker}
        onConfirm={addSelected}
      />
    )
  }

  function renderSelector(s: SelectorSpec) {
    const opts = optionsOf(s)
    if (s.kind === 'cascade') {
      const groupOpts = opts.filter((o) => !o.parent)
      const leafAll = opts.filter((o) => !!o.parent)
      const currentLeaf = selectorValues[s.key] ?? ''
      const currentGroup =
        groupOpts.find((g) => leafAll.some((l) => l.parent === g.value && l.value === currentLeaf))?.value ??
        groupOpts.find((g) => leafAll.some((l) => l.parent === g.value))?.value ??
        groupOpts[0]?.value ??
        ''
      const leaves = leafAll
        .filter((l) => l.parent === currentGroup)
        .map((l) => ({ value: l.value, label: l.label, hint: l.hint }))
      return (
        <Fragment key={s.key}>
          <div className="add-room-field min-w-0">
            <span className="add-room-field__label">{s.group_label ?? '分组'}</span>
            <SelectField
              value={currentGroup}
              options={groupOpts.map((o) => ({ value: o.value, label: o.label }))}
              title={s.group_label ?? s.label}
              className="add-room-select"
              disabled={modelLoading}
              onChange={(v) => {
                const first = leafAll.find((l) => l.parent === v)
                setSelectorValues((prev) => ({ ...prev, [s.key]: first?.value ?? '' }))
              }}
            />
          </div>
          <div className="add-room-field min-w-0">
            <span className="add-room-field__label">{s.label}</span>
            <SelectField
              value={currentLeaf}
              options={leaves}
              title={s.label}
              className="add-room-select"
              disabled={modelLoading}
              onChange={(v) => setSelectorValues((prev) => ({ ...prev, [s.key]: v }))}
            />
          </div>
        </Fragment>
      )
    }
    return (
      <div key={s.key} className="add-room-field min-w-0" title={s.hint ?? s.label}>
        <span className="add-room-field__label">{s.label}</span>
        <SelectField
          value={selectorValues[s.key] ?? s.default}
          options={opts.map((o) => ({ value: o.value, label: o.label, hint: o.hint }))}
          title={s.hint ? `${s.label} · ${s.hint}` : s.label}
          className="add-room-select"
          disabled={modelLoading}
          onChange={(v) => setSelectorValues((prev) => ({ ...prev, [s.key]: v }))}
        />
      </div>
    )
  }

  return (
    <AppPush title="添加直播间" onBack={onBack} scrollMode="top">
      <div className="flex flex-col gap-5 pb-8 pt-1">
        <Group title="平台">
          <div className="flex gap-3 px-4">
            <div className="add-room-field min-w-0 flex-1">
              <span className="add-room-field__label">平台类别</span>
              <SelectField
                value={category}
                options={PLATFORM_CATEGORY_ORDER.map((c) => ({
                  value: c,
                  label: PLATFORM_CATEGORY_LABELS[c],
                }))}
                title="平台类别"
                className="add-room-select"
                onChange={(v) => {
                  setCategory(v as PlatformCategoryKey)
                  setPlatformPick('')
                }}
              />
            </div>
            <div className="add-room-field min-w-0 flex-1">
              <span className="add-room-field__label">平台</span>
              <SelectField
                value={platform}
                options={platformOptions}
                title="选择平台"
                placeholder="选择平台"
                className="add-room-select"
                onChange={setPlatformPick}
              />
            </div>
          </div>

          {selectors.length > 0 && (
            <>
              <Divider />
              <div className="grid grid-cols-2 gap-x-3 px-4">
                {selectors.map((s) => renderSelector(s))}
              </div>
            </>
          )}
        </Group>

        <Group title="房间">
          <div className="px-4 py-3">
            <textarea
              value={line}
              onChange={(e) => setLine(e.target.value.replace(/[\r\n]+/g, ' '))}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.nativeEvent.isComposing) {
                  e.preventDefault()
                  openSearch()
                }
              }}
              rows={2}
              placeholder={addModel?.search.hint ?? '输入主播 ID 或主播名字'}
              className="add-room-textarea"
            />
          </div>
        </Group>

        <div className="flex gap-2">
          <button
            type="button"
            disabled={creating || modelLoading || !addModel || !line.trim()}
            onClick={openSearch}
            className="add-room-submit flex-1"
          >
            {creating ? '添加中…' : '添加'}
          </button>
          <button
            type="button"
            disabled={creating || modelLoading || !addModel?.candidate}
            onClick={openBrowse}
            className="add-room-submit add-room-submit--ghost flex-1"
          >
            查看列表
          </button>
        </div>
      </div>
    </AppPush>
  )
}

/* ─────────────────────────────────────────────────────── 添加 / 编辑 ── */

function RoomEditor({ room, onBack }: { room: Room | null; onBack: () => void }) {
  const createRoom = useAppStore((s) => s.createRoom)
  const patchRoom = useAppStore((s) => s.patchRoom)
  const deleteRoom = useAppStore((s) => s.deleteRoom)
  const { toast } = useOverlay()

  const [url, setUrl] = useState(room?.live_url ?? '')
  const [platform] = useState(room?.platform ?? '')
  const [name, setName] = useState(room?.name ?? '')
  const [important, setImportant] = useState(room?.important ?? false)
  const [enabled, setEnabled] = useState(room?.enabled ?? true)
  const [probe, setProbe] = useState<Awaited<ReturnType<typeof api.testPlatform>> | null>(null)
  const [checking, setChecking] = useState(false)
  const [busy, setBusy] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState(false)

  async function check(): Promise<void> {
    if (!url.trim() || !platform) {
      toast('先填写链接并选择平台', 'warn')
      return
    }
    setChecking(true)
    try {
      const r = await api.testPlatform(platform, url.trim())
      setProbe(r)
      toast(r.live ? `在播：${r.host_name ?? r.room_name ?? ''}` : '当前离线', r.live ? 'success' : 'info')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setChecking(false)
    }
  }

  async function save(): Promise<void> {
    if (busy) return
    if (!url.trim()) {
      toast('请填写直播链接', 'warn')
      return
    }
    setBusy(true)
    try {
      if (room) {
        await patchRoom(room.id, {
          url: url.trim(),
          name,
          important,
          enabled,
          ...(platform ? { platform } : {}),
        })
      } else {
        await createRoom({
          url: url.trim(),
          platform: platform || undefined,
          name,
          important,
          enabled,
          cover: probe?.cover ?? undefined,
          host_name: probe?.host_name ?? undefined,
          room_name: probe?.room_name ?? undefined,
          live_status: probe?.live_status ?? undefined,
        })
      }
      toast('已保存', 'success')
      onBack()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function remove(): Promise<void> {
    if (!room) return
    setBusy(true)
    try {
      await deleteRoom(room.id)
      setConfirmDelete(false)
      toast('已删除', 'success')
      onBack()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  return (
    <AppPush
      title={room ? '编辑直播间' : '添加直播间'}
      onBack={onBack}
      scrollMode="top"
      right={
        <button
          type="button"
          className="app-push__back"
          style={{ width: 'auto', paddingLeft: 8, paddingRight: 8 }}
          disabled={busy}
          onClick={() => void save()}
        >
          <span className="font-semibold">{busy ? '保存中…' : '保存'}</span>
        </button>
      }
    >
      <div className="flex flex-col gap-4 pb-8 pt-2">
        <Group title="直播地址">
          <label className="flex min-h-[48px] items-center gap-3 px-4">
            <input
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder="https://… 或房间号"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
              className="min-w-0 flex-1 !bg-transparent py-3 text-[16px] text-[var(--ink)] outline-none"
            />
          </label>
          {room && (
            <>
              <Divider />
              <a
                href={room.live_url}
                target="_blank"
                rel="noreferrer"
                className="flex min-h-[48px] items-center justify-between px-4 text-[16px] text-[var(--brand)] active:bg-[var(--ios-fill)]"
              >
                在浏览器打开直播间
                <ExternalLink size={16} className="shrink-0 opacity-70" />
              </a>
            </>
          )}
        </Group>

        <Group title="备注">
          <label className="flex min-h-[48px] items-center gap-3 px-4">
            <span className="w-[56px] shrink-0 text-[14px] text-[var(--mute)]">名称</span>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="留空则用主播名"
              className="min-w-0 flex-1 !bg-transparent py-3 text-[16px] text-[var(--ink)] outline-none"
            />
          </label>
        </Group>

        <Group>
          <SwitchRow label="启用监控" value={enabled} onChange={setEnabled} />
          <Divider />
          <SwitchRow label="标记为重要" value={important} onChange={setImportant} />
        </Group>

        <Group title="检查">
          <button
            type="button"
            className="flex min-h-[48px] w-full items-center justify-between px-4 text-left active:bg-[var(--ios-fill)]"
            disabled={checking}
            onClick={() => void check()}
          >
            <span className="text-[16px] text-[var(--ink)]">检查直播状态</span>
            <span className="text-[14px] text-[var(--brand)]">{checking ? '检查中…' : '检查'}</span>
          </button>
          {probe && (
            <>
              <Divider />
              <div className="px-4 py-3 text-[13px] text-[var(--mute)]">
                <div>状态：{probe.live ? '在播' : '离线'}</div>
                {probe.host_name && <div>主播：{probe.host_name}</div>}
                {probe.room_name && <div>标题：{probe.room_name}</div>}
                {probe.stream_error && <div className="text-red-500">取流失败：{probe.stream_error}</div>}
              </div>
            </>
          )}
        </Group>

        {room && (
          <button
            type="button"
            className="mt-2 h-12 w-full rounded-[12px] bg-white text-[16px] font-semibold text-red-500 active:opacity-70"
            onClick={() => setConfirmDelete(true)}
          >
            删除直播间
          </button>
        )}
      </div>

      <AppCenterModal
        open={confirmDelete}
        title="删除直播间"
        onClose={() => setConfirmDelete(false)}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)]"
              onClick={() => setConfirmDelete(false)}
            >
              取消
            </button>
            <button
              type="button"
              className="h-11 flex-1 rounded-[10px] bg-red-500 text-[16px] font-semibold text-white disabled:opacity-50"
              disabled={busy}
              onClick={() => void remove()}
            >
              删除
            </button>
          </div>
        }
      >
        <p className="text-[15px] text-[var(--ink)]">
          确定删除「{room?.name || room?.id}」？已有录像不会被删除。
        </p>
      </AppCenterModal>
    </AppPush>
  )
}

function Group({ title, children }: { title?: string; children: React.ReactNode }) {
  return (
    <div>
      {title ? <div className="ios-group-title">{title}</div> : null}
      <div className="ios-group">{children}</div>
    </div>
  )
}

function Divider() {
  return <div className="ml-4 h-px bg-[var(--hairline)]" />
}

function SwitchRow({
  label,
  value,
  onChange,
}: {
  label: string
  value: boolean
  onChange: (v: boolean) => void
}) {
  return <SwToggle label={label} checked={value} onChange={onChange} />
}
