'use client'

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Loader2, Search, Video, X } from 'lucide-react'
import { api } from '@/lib/api/client'
import { coverUrl } from '@/lib/api/cover'
import { AppPush } from '@/components/ui/AppPush'
import { SmartCover } from '@/components/ui/SmartCover'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { roomTypeBadge } from './useRoomRuntime'
import { cn } from '@/lib/utils'

export type CandKind = 'baoyu' | 'duocai' | 'bigo' | 'stripchat' | 'fc2' | 'nsfw' | 'raw'

export interface CandItem {
  /** 唯一键（房间号 / 主播名 / 原始输入） */
  key: string
  name: string
  title: string
  cover: string | null
  online: boolean
  viewers: number
  adult?: boolean
  /** 鲍鱼房间类型（App 原生枚举）：0 免费 / 1 门票 / 2 计时 / 3 密码 / 4 等级。 */
  roomType?: number
  /** 建房间用的 url；raw 模式下就是用户输入的原串 */
  url: string
}

const PAGE_SIZE = 60

function baoyuRoomTypeBadge(roomType: number | undefined, kind: CandKind) {
  if (kind !== 'baoyu') return null
  return roomTypeBadge(roomType)
}

/**
 * 在线房间候选页（添加直播间第二步）。
 * 「添加」按钮直接推进来的 AppPush 子页（原 AppCenterModal 弹窗）。
 *
 * - 聚合平台 / BIGO / NSFW 一次拉全量，搜索走本地过滤
 * - Stripchat / FC2 / NSFW 支持分页「加载更多」
 * - raw 模式：把用户输入的每一行作为候选，逐行调 `testPlatform` 探测
 */
export function CandidatePickerPage({
  kind,
  platform,
  subPlatform,
  tab,
  region,
  adult,
  initialLines,
  onBack,
  onConfirm,
}: {
  kind: CandKind
  platform: string
  subPlatform?: number
  tab?: string
  region?: string
  adult?: string
  initialLines?: string[]
  onBack: () => void
  onConfirm: (items: CandItem[]) => Promise<void> | void
}) {
  const { toast } = useOverlay()
  const [items, setItems] = useState<CandItem[]>([])
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [q, setQ] = useState('')
  const [loading, setLoading] = useState(false)
  const [loadingMore, setLoadingMore] = useState(false)
  const [offset, setOffset] = useState(0)
  const [total, setTotal] = useState(0)
  const [confirming, setConfirming] = useState(false)
  const seq = useRef(0)

  const paged = kind === 'stripchat' || kind === 'fc2' || kind === 'nsfw'

  /** 拉一页（或全量）数据；append 用于「加载更多」。 */
  const load = useCallback(
    async (append = false): Promise<void> => {
      const mySeq = ++seq.current
      if (append) setLoadingMore(true)
      else setLoading(true)
      try {
        if (kind === 'raw') {
          const lines = [...new Set((initialLines ?? []).map((l) => l.trim()).filter(Boolean))]
          const base: CandItem[] = lines.map((l) => ({
            key: l,
            name: l,
            title: '',
            cover: null,
            online: false,
            viewers: 0,
            url: l,
          }))
          setItems(base)
          setSelected(new Set(base.map((b) => b.key)))
          setTotal(base.length)
          // 逐条探测，拿到主播名/标题/封面
          await Promise.all(
            base.map(async (cand) => {
              try {
                const d = await api.testPlatform(platform, cand.url)
                if (seq.current !== mySeq) return
                setItems((prev) =>
                  prev.map((it) =>
                    it.key === cand.key
                      ? {
                          ...it,
                          name: (d.host_name || '').trim() || it.name,
                          title: (d.room_name || '').trim(),
                          cover: d.cover ?? null,
                          online: !!d.live,
                        }
                      : it,
                  ),
                )
              } catch {
                // 单行探测失败不影响其它行
              }
            }),
          )
          return
        }

        const nextOffset = append ? offset : 0
        let mapped: CandItem[] = []
        let nextTotal = 0

        if (kind === 'baoyu' || kind === 'duocai') {
          const plat = Number(subPlatform ?? 0)
          const r =
            kind === 'duocai' ? await api.duocaiRooms(plat, '') : await api.baoyuRooms(plat, '')
          mapped = r.rooms.map((x) => ({
            key: String(x.room_id),
            name: x.name,
            title: x.title,
            cover: x.cover,
            online: x.online,
            viewers: x.viewers,
            roomType: x.room_type,
            url: `${plat}/${x.room_id}`,
          }))
          nextTotal = mapped.length
          // 多彩列表接口的 online 不是真值（f12 才是）：批量补一次在线真值
          if (kind === 'duocai' && mapped.length) {
            try {
              const online = await api.duocaiOnline(
                mapped.map((m) => Number(m.key)).filter((n) => Number.isFinite(n)),
              )
              mapped = mapped.map((m) => ({ ...m, online: online[m.key] ?? m.online }))
            } catch {
              // 真值查询失败就沿用列表自带的状态
            }
          }
        } else if (kind === 'bigo') {
          const r = await api.bigoRooms(tab ?? 'all', '')
          mapped = r.rooms.map((x) => ({
            key: String(x.room_id),
            name: x.name,
            title: x.title,
            cover: x.cover,
            online: x.online,
            viewers: x.viewers,
            url: `https://www.bigo.tv/${x.room_id}`,
          }))
          nextTotal = mapped.length
        } else if (kind === 'stripchat') {
          const r = await api.stripchatRooms(tab ?? 'all', '', PAGE_SIZE, nextOffset)
          mapped = r.rooms.map((x) => ({
            key: x.username,
            name: x.username,
            title: x.status,
            cover: x.cover || x.avatar,
            online: x.online,
            viewers: x.viewers,
            url: x.url,
          }))
          nextTotal = r.total
        } else if (kind === 'fc2') {
          const r = await api.fc2Rooms(tab ?? 'all', '', PAGE_SIZE, nextOffset)
          mapped = r.rooms.map((x) => ({
            key: x.id,
            name: x.name,
            title: x.title,
            cover: x.cover,
            online: x.online,
            viewers: x.viewers,
            url: x.url,
          }))
          nextTotal = r.total
        } else {
          const r = await api.nsfwRooms(platform, tab ?? 'all', '', PAGE_SIZE, nextOffset, region ?? '')
          mapped = r.rooms.map((x) => ({
            key: x.id,
            name: x.name,
            title: x.title,
            cover: x.cover,
            online: x.online,
            viewers: x.viewers,
            adult: x.adult,
            url: x.url,
          }))
          nextTotal = r.total
        }

        if (seq.current !== mySeq) return
        setItems((prev) => {
          if (!append) return mapped
          const seen = new Set(prev.map((p) => p.key))
          return [...prev, ...mapped.filter((m) => !seen.has(m.key))]
        })
        setOffset(nextOffset + mapped.length)
        setTotal(nextTotal)
      } catch (e) {
        toast((e as Error).message, 'error')
      } finally {
        if (seq.current === mySeq) {
          setLoading(false)
          setLoadingMore(false)
        }
      }
    },
    [initialLines, kind, offset, platform, region, subPlatform, tab, toast],
  )

  // 进入本页 = 外部事件：重置本地选中态并拉取候选
  useEffect(() => {
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    setItems([])
    setSelected(new Set())
    setQ('')
    setOffset(0)
    setTotal(0)
    void load(false)
    // 只在数据源变化时重载，offset 变化由「加载更多」自己驱动
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind, platform, subPlatform, tab, region, adult])

  const shown = useMemo(() => {
    const kw = q.trim().toLowerCase()
    let list = items
    if (adult === 'normal') list = list.filter((it) => !it.adult)
    else if (adult === 'adult') list = list.filter((it) => it.adult)
    if (!kw) return list
    return list.filter((it) => `${it.name}${it.title}`.toLowerCase().includes(kw))
  }, [adult, items, q])

  const allSelected = shown.length > 0 && shown.every((it) => selected.has(it.key))

  function toggleAll(): void {
    setSelected((prev) => {
      const next = new Set(prev)
      if (allSelected) shown.forEach((it) => next.delete(it.key))
      else shown.forEach((it) => next.add(it.key))
      return next
    })
  }

  function toggle(key: string): void {
    setSelected((prev) => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  async function confirm(): Promise<void> {
    const picked = items.filter((it) => selected.has(it.key))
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

  return (
    <AppPush
      title="选择房间"
      onBack={onBack}
      scrollMode="top"
      bodyClassName="cand-page-body"
      right={
        kind !== 'raw' ? (
          <button
            type="button"
            className="app-push__back"
            style={{ width: 'auto', paddingLeft: 8, paddingRight: 8 }}
            onClick={toggleAll}
          >
            <span className="font-semibold">{allSelected ? '取消全选' : '全选'}</span>
          </button>
        ) : undefined
      }
    >
      {kind !== 'raw' && (
        <div className="cand-page__search">
          <div className="flex min-w-0 flex-1 items-center gap-1.5 rounded-[12px] bg-[var(--ios-fill)] px-3">
            <Search size={15} className="shrink-0 text-[var(--mute)]" />
            <input
              value={q}
              onChange={(e) => setQ(e.target.value)}
              placeholder="搜索主播名字…"
              className="min-w-0 flex-1 !bg-transparent py-2.5 text-[15px] text-[var(--ink)] outline-none"
            />
            {q && (
              <button type="button" aria-label="清空" onClick={() => setQ('')}>
                <X size={15} className="text-[var(--mute)]" />
              </button>
            )}
          </div>
        </div>
      )}

      {loading ? (
        <div className="flex items-center justify-center gap-2 py-16 text-[14px] text-[var(--mute)]">
          <Loader2 size={16} className="animate-spin" />
          加载中…
        </div>
      ) : shown.length === 0 ? (
        <div className="py-16 text-center text-[14px] text-[var(--mute)]">没有匹配的房间</div>
      ) : (
        <div className="cand-page__grid">
          {shown.map((it) => {
            const on = selected.has(it.key)
            const src = coverUrl(it.cover, platform)
            const typeBadge = baoyuRoomTypeBadge(it.roomType, kind)
            return (
              <button
                key={it.key}
                type="button"
                onClick={() => toggle(it.key)}
                className={cn('cand-card', on && 'cand-card--on')}
              >
                <div className="relative aspect-[4/3] w-full bg-[var(--ios-fill)]">
                  {src ? (
                    <SmartCover key={src} src={src} className="h-full w-full object-cover" />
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
                  {typeBadge && (
                    <span
                      className={cn(
                        'absolute right-1 top-1 rounded px-1 text-[9px] font-bold',
                        typeBadge.cls,
                      )}
                    >
                      {typeBadge.label}
                    </span>
                  )}
                  {it.adult && (
                    <span
                      className={cn(
                        'absolute top-1 rounded bg-black/60 px-1 text-[9px] font-bold text-white',
                        typeBadge ? 'right-11' : 'right-1',
                      )}
                    >
                      19+
                    </span>
                  )}
                  {on && (
                    <span className="absolute bottom-1 right-1 flex h-5 w-5 items-center justify-center rounded-full bg-[var(--brand)] text-[11px] font-bold text-white">
                      ✓
                    </span>
                  )}
                </div>
                <div className="px-2.5 py-2">
                  <div className="truncate text-[13px] font-semibold text-[var(--ink)]">{it.name}</div>
                  <div className="truncate text-[11px] text-[var(--mute)]">
                    {it.title || (it.online ? '在线' : '离线')}
                    {it.viewers > 0 ? ` · ${it.viewers}` : ''}
                  </div>
                </div>
              </button>
            )
          })}
        </div>
      )}

      {paged && offset < total && (
        <button
          type="button"
          disabled={loadingMore}
          className="mb-2 mt-2 h-10 w-full rounded-[10px] bg-[var(--ios-fill)] text-[14px] font-medium text-[var(--brand)] disabled:opacity-50"
          onClick={() => void load(true)}
        >
          {loadingMore ? '加载中…' : '加载更多'}
        </button>
      )}

      {!loading && (
        <div className="cand-page__foot">
          <span className="cand-page__count">
            已选 {selected.size} / {items.length}
            {paged && total > offset ? ` · 共 ${total}` : ''}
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
