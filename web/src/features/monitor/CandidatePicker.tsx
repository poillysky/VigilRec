'use client'

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { ChevronDown, Loader2, Search, Video, X } from 'lucide-react'
import { api } from '@/lib/api/client'
import { coverUrl } from '@/lib/api/cover'
import type { AddModel, CandidateRoom } from '@/lib/api/types'
import { AppPush } from '@/components/ui/AppPush'
import { SelectField } from '@/components/ui/SelectField'
import { SmartCover } from '@/components/ui/SmartCover'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { cn } from '@/lib/utils'

const PAGE_SIZE = 60

/** 角标配色档（与后端 CandidateBadge.tone 对齐）。 */
const TONE_CLS: Record<string, string> = {
  amber: 'bg-amber-500 text-white',
  sky: 'bg-sky-500 text-white',
  violet: 'bg-violet-500 text-white',
  rose: 'bg-rose-500 text-white',
  muted: 'bg-slate-500/85 text-white',
}

export type PickerMode = 'search' | 'browse'

interface RoomTypeOption {
  value: number
  label: string
  tone: string
}

function matchesRoomType(it: CandidateRoom, rt: RoomTypeOption): boolean {
  const { badges } = it
  // 0 = 免费：无房间类型/付费/PK 任一付费角标（鲍鱼免费大厅、多彩免费房）。
  if (rt.value === 0) {
    return !badges.some((b) => b.kind === 'room_type' || b.kind === 'paid' || b.kind === 'pk')
  }
  // 多彩「付费」聚合按场/按分钟（paid 角标）。
  if (rt.label === '付费') return badges.some((b) => b.kind === 'paid')
  return badges.some((b) => b.label === rt.label)
}

/**
 * 统一候选确认页（添加直播间第二步，两种方式共用）：
 * - `search`：方式一 —— 把 textarea 输入带到平台搜索，展示匹配候选；
 *   无列表能力的平台（resolve_only）由后端把输入解析成单个候选。
 * - `browse`：方式二 —— 展示平台全量房间列表，页内搜索框走服务端搜索。
 *
 * 两个入口最终都通过 `onConfirm` 走批量添加进监控列表。
 */
export function CandidatePickerPage({
  platform,
  addModel,
  selectors,
  roomTypes,
  mode,
  initialQuery,
  onBack,
  onConfirm,
}: {
  platform: string
  addModel: AddModel
  selectors: Record<string, string>
  roomTypes: RoomTypeOption[]
  mode: PickerMode
  initialQuery?: string
  onBack: () => void
  onConfirm: (items: CandidateRoom[]) => Promise<void> | void
}) {
  const { toast } = useOverlay()
  const [items, setItems] = useState<CandidateRoom[]>([])
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [q, setQ] = useState(() => (mode === 'search' ? (initialQuery ?? '') : ''))
  const [loading, setLoading] = useState(false)
  const [loadingMore, setLoadingMore] = useState(false)
  const [total, setTotal] = useState(0)
  const [hasMore, setHasMore] = useState(false)
  const [confirming, setConfirming] = useState(false)
  const initialTag = roomTypes[0] ? String(roomTypes[0].value) : ''
  const [roomTag, setRoomTag] = useState(initialTag)
  const seq = useRef(0)
  const nextOffsetRef = useRef<number | null>(null)
  const sentinelRef = useRef<HTMLDivElement>(null)
  /** 防止 IntersectionObserver 在 loadingMore 状态生效前重复触发翻页。 */
  const moreGuardRef = useRef(false)
  /** 自动加载失败后暂停，避免哨兵仍可见时连续重试刷提示；手动点按钮或换查询恢复。 */
  const moreFailedRef = useRef(false)

  const sortSpec = useMemo(
    () => addModel.candidate?.selectors.find((s) => s.key === 'sort') ?? null,
    [addModel],
  )
  const sortOptions = useMemo(
    () =>
      sortSpec && sortSpec.options.type === 'static'
        ? sortSpec.options.options.map((o) => ({ value: o.value, label: o.label, hint: o.hint }))
        : [],
    [sortSpec],
  )
  const [sort, setSort] = useState(() => sortSpec?.default ?? '')

  const effectiveSelectors = useMemo(() => {
    const next: Record<string, string> = {}
    for (const [key, value] of Object.entries(selectors)) {
      if (key !== 'sort') next[key] = value
    }
    if (sort) next.sort = sort
    return next
  }, [selectors, sort])
  const selectorsJson = useMemo(() => JSON.stringify(effectiveSelectors), [effectiveSelectors])
  const paged = addModel.candidate?.paging === 'offset'

  const load = useCallback(
    async (append: boolean, keyword: string): Promise<void> => {
      if (append && moreGuardRef.current) return
      const mySeq = ++seq.current
      if (append) {
        moreGuardRef.current = true
        setLoadingMore(true)
      } else {
        moreGuardRef.current = false
        moreFailedRef.current = false
        setLoadingMore(false)
        setLoading(true)
        setItems([])
        nextOffsetRef.current = null
        setHasMore(false)
      }
      try {
        const offset = append ? (nextOffsetRef.current ?? 0) : 0
        const out = await api.listCandidates(platform, {
          selectors: JSON.parse(selectorsJson) as Record<string, string>,
          q: keyword.trim() || undefined,
          limit: PAGE_SIZE,
          offset,
        })
        if (seq.current !== mySeq) return
        setItems((prev) => {
          if (!append) return out.items
          const seen = new Set(prev.map((p) => p.key))
          return [...prev, ...out.items.filter((it) => !seen.has(it.key))]
        })
        nextOffsetRef.current = out.next_offset
        setTotal(out.total)
        setHasMore(out.has_more && out.next_offset !== null)
      } catch (e) {
        if (seq.current === mySeq) {
          if (append) moreFailedRef.current = true
          toast((e as Error).message, 'error')
        }
      } finally {
        if (seq.current === mySeq) {
          if (append) moreGuardRef.current = false
          setLoading(false)
          setLoadingMore(false)
        }
      }
    },
    [platform, selectorsJson, toast],
  )

  // 只有切换平台/排序/房间类型集合时才重置类型标签与已选（React 推荐的
  // 「渲染期随 props 调整 state」写法，避免 effect 内 setState 级联渲染）；
  // 关键词搜索重载列表不得把用户已选的房间和当前类型标签清掉。
  const ctxKey = `${platform}|${selectorsJson}|${initialTag}`
  const [ctxKeyState, setCtxKeyState] = useState(ctxKey)
  if (ctxKeyState !== ctxKey) {
    setCtxKeyState(ctxKey)
    setSelected(new Set())
    setRoomTag(initialTag)
  }

  // 页面自动加载：哨兵滚动进可视区（提前 240px）即加载下一页。
  useEffect(() => {
    if (!paged || !hasMore || loading || loadingMore || moreFailedRef.current) return
    const sentinel = sentinelRef.current
    if (!sentinel || typeof IntersectionObserver === 'undefined') return
    const root = sentinel.closest<HTMLElement>('.app-push__body')
    const io = new IntersectionObserver(
      (entries) => {
        if (
          entries.some((e) => e.isIntersecting) &&
          !moreGuardRef.current &&
          !moreFailedRef.current
        ) {
          void load(true, q)
        }
      },
      { root, rootMargin: '240px 0px' },
    )
    io.observe(sentinel)
    return () => io.disconnect()
  }, [paged, hasMore, loading, loadingMore, load, q])

  // 搜索输入防抖（含首屏）：q 变化即重查，分页由「加载更多」自己驱动。
  useEffect(() => {
    const handle = window.setTimeout(() => {
      void load(false, q)
    }, 300)
    return () => window.clearTimeout(handle)
  }, [q, load])

  function toggle(key: string): void {
    setSelected((prev) => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  /** 有房间类型声明的平台（如鲍鱼：免费大厅/门票/计时/密码/等级）才显示类型滑块。 */
  const activeRoomType = useMemo(
    () => roomTypes.find((rt) => String(rt.value) === roomTag) ?? null,
    [roomTypes, roomTag],
  )

  const visibleItems = useMemo(() => {
    if (!activeRoomType) return items
    return items.filter((it) => matchesRoomType(it, activeRoomType))
  }, [items, activeRoomType])

  async function confirm(): Promise<void> {
    const picked = visibleItems.filter((it) => selected.has(it.key))
    if (!picked.length) {
      toast('请选择至少一个房间', 'warn')
      return
    }
    setConfirming(true)
    try {
      await onConfirm(picked)
    } finally {
      setConfirming(false)
    }
  }

  const searchPlaceholder =
    mode === 'search'
      ? '输入主播 ID 或名字搜索…'
      : '在列表内搜索主播名字…'

  return (
    <AppPush
      title="选择房间"
      onBack={onBack}
      scrollMode="top"
      bodyClassName="cand-page-body"
      right={
        sortSpec && sortOptions.length > 0 ? (
          <SelectField
            value={sort}
            options={sortOptions}
            title={sortSpec.hint ? `${sortSpec.label} · ${sortSpec.hint}` : sortSpec.label}
            className="cand-sort-select"
            onChange={setSort}
          />
        ) : undefined
      }
    >
      <div className="cand-page__search">
        <div className="flex min-w-0 items-center gap-1.5 rounded-[12px] bg-[var(--ios-fill)] px-3">
          <Search size={15} className="shrink-0 text-[var(--mute)]" />
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder={searchPlaceholder}
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            className="min-w-0 flex-1 !bg-transparent py-2.5 text-[15px] text-[var(--ink)] outline-none"
          />
          {q && (
            <button type="button" aria-label="清空" onClick={() => setQ('')}>
              <X size={15} className="text-[var(--mute)]" />
            </button>
          )}
        </div>
        {roomTypes.length > 0 && (
          <div className="cand-page__tags" role="tablist" aria-label="房间类型">
            {roomTypes.map((rt) => {
              const active = roomTag === String(rt.value)
              return (
                <button
                  key={rt.value}
                  type="button"
                  role="tab"
                  aria-selected={active}
                  onClick={() => {
                    setRoomTag(String(rt.value))
                    setSelected(new Set())
                  }}
                  className={cn('cand-tag', active && 'cand-tag--on')}
                >
                  {rt.label}
                </button>
              )
            })}
          </div>
        )}
      </div>

      {confirming ? (
        <div className="flex items-center justify-center gap-2 py-16 text-[14px] text-[var(--mute)]">
          <Loader2 size={16} className="animate-spin" />
          添加中…
        </div>
      ) : loading ? (
        <div className="flex items-center justify-center gap-2 py-16 text-[14px] text-[var(--mute)]">
          <Loader2 size={16} className="animate-spin" />
          加载中…
        </div>
      ) : items.length === 0 ? (
        <div className="py-16 text-center text-[14px] text-[var(--mute)]">没有匹配的房间</div>
      ) : visibleItems.length === 0 ? (
        <div className="py-16 text-center text-[14px] text-[var(--mute)]">该类型暂无房间</div>
      ) : (
        <div className="cand-page__grid">
          {visibleItems.map((it) => {
            const on = selected.has(it.key)
            const src = coverUrl(it.cover, platform)
            return (
              <button
                key={it.key}
                type="button"
                onClick={() => toggle(it.key)}
                className={cn('cand-card', on && 'cand-card--on')}
              >
                <div className="relative aspect-[4/3] w-full bg-[var(--ios-fill)]">
                  {src ? (
                    <SmartCover
                      src={src}
                      loading="lazy"
                      className="h-full w-full object-cover"
                    />
                  ) : (
                    <span className="flex h-full w-full items-center justify-center opacity-30">
                      <Video size={20} strokeWidth={1.6} />
                    </span>
                  )}
                  {it.online && (
                    <span className="absolute left-1 top-1 rounded bg-red-500 px-1 text-[9px] font-bold text-white">
                      LIVE
                    </span>
                  )}
                  <span className="absolute right-1 top-1 flex max-w-[85%] items-center gap-1">
                    {it.badges.map((b, i) => (
                      <span
                        key={`${b.kind}-${i}`}
                        className={cn(
                          'shrink-0 rounded px-1 text-[9px] font-bold',
                          TONE_CLS[b.tone] ?? TONE_CLS.muted,
                        )}
                      >
                        {b.label}
                      </span>
                    ))}
                    {it.adult && (
                      <span className="shrink-0 rounded bg-black/60 px-1 text-[9px] font-bold text-white">
                        19+
                      </span>
                    )}
                  </span>
                  {on && (
                    <span className="absolute bottom-1 right-1 flex h-5 w-5 items-center justify-center rounded-full bg-[var(--brand)] text-[11px] font-bold text-white">
                      ✓
                    </span>
                  )}
                </div>
                <div className="px-2.5 py-2">
                  <div className="flex min-w-0 items-baseline gap-1">
                    <span className="truncate text-[13px] font-semibold text-[var(--ink)]">
                      {it.name}
                    </span>
                    {it.viewers > 0 && (
                      <span className="shrink-0 text-[11px] text-[var(--mute)] tabular-nums">
                        · {it.viewers}
                      </span>
                    )}
                  </div>
                  <div className="truncate text-[11px] text-[var(--mute)]">
                    {it.title || (it.online ? '在线' : '离线')}
                  </div>
                </div>
              </button>
            )
          })}
        </div>
      )}

      {paged && items.length > 0 && (
        <div ref={sentinelRef} className="cand-page__sentinel" aria-hidden />
      )}

      {paged && hasMore && (
        <div className="cand-page__more-wrap">
          <button
            type="button"
            disabled={loadingMore}
            className="cand-page__more"
            onClick={() => {
              moreFailedRef.current = false
              void load(true, q)
            }}
          >
            {loadingMore ? (
              <Loader2 size={15} className="animate-spin" />
            ) : (
              <ChevronDown size={15} strokeWidth={2.2} />
            )}
            <span>{loadingMore ? '加载中…' : '加载更多'}</span>
          </button>
        </div>
      )}

      {!loading && (
        <div className="cand-page__foot">
          <span className="cand-page__count">
            已选 {selected.size} / {visibleItems.length}
            {paged && total > items.length ? ` · 共 ${total}` : ''}
          </span>
          <button
            type="button"
            disabled={confirming}
            className="cand-page__submit"
            onClick={() => void confirm()}
          >
            {confirming ? '添加中…' : '添加'}
          </button>
        </div>
      )}
    </AppPush>
  )
}
