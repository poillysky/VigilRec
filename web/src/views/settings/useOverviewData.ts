// 概览数据（E-01）：/api/info、负载 KPI、缓存/封面缓存、进程采样。
import { computed, ref } from 'vue'
import { api } from '../../api/client'
import { useAppStore } from '../../stores/app'
import { describeError, ui } from '../../stores/ui'
import type { CacheStatus, CoverStat, InfoResponse } from '../../api/types'
import { useDiskStats } from './useDiskStats'

function createOverviewData() {
  const store = useAppStore()
  const { fmtBytes } = useDiskStats()

// ---- 运行状态 KPI（/api/system + /api/stats 真值）
interface Kpi {
  k: string
  v: string | number
  c: string
  sub?: string
  hint?: string
  onClick?: () => void
}


const info = ref<InfoResponse | null>(null)
const cpuPct = computed(() => Math.round((store.load?.cpu ?? 0) * 100))
const memPct = computed(() => {
  const l = store.load
  if (!l || !l.mem_total) return 0
  return Math.round((l.mem_used / l.mem_total) * 100)
})

// ---------------------------------------------------------------- 运行时缓存
//
// 「缓存」= `data/` 下可再生的 ML 样本/模型 + CDN 选路评分账，删掉只丢学习进度，
// 不碰录像与状态库。占用走 `/api/cache`，清理走 `/api/cache/clear`。
const cache = ref<CacheStatus | null>(null)
const cacheBusy = ref(false)
/** 缓存详情弹窗开关（KPI「缓存」卡片点开）。 */
const cacheOpen = ref(false)
async function loadCache(): Promise<void> {
  try {
    cache.value = await api.cache()
  } catch {
    cache.value = null
  }
}
async function clearCache(): Promise<void> {
  const ok = await ui.confirm({
    title: '清理缓存',
    message: '清空 CDN 选路样本、开播规律样本与两个预测模型？只影响学习进度，不会删除任何录像。',
    confirmText: '清理',
    danger: true,
  })
  if (!ok) return
  cacheBusy.value = true
  try {
    const r = await api.clearCache()
    ui.toast({ message: `已清理 ${fmtBytes(r.freed_bytes)}（${r.removed} 个文件）`, kind: 'ok' })
    await loadCache()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    cacheBusy.value = false
  }
}
// ---------------------------------------------------------------- 封面缓存
//
// 各平台封面统一走 `/api/cover?u=<原 URL>`，后端取一次落盘 `data/covers/`。
// 与上面的「运行时缓存」分开：那个删了会丢学习进度，这个删了只是下次重取，
// 风险不对等，所以单独一个按钮、单独一段说明。
const covers = ref<CoverStat | null>(null)
const coversBusy = ref(false)
async function loadCovers(): Promise<void> {
  try {
    covers.value = await api.coverStat()
  } catch {
    covers.value = null
  }
}
async function clearCovers(): Promise<void> {
  const ok = await ui.confirm({
    title: '清空封面缓存',
    message: '删除已缓存的平台封面图？下次打开列表会重新向外站取一次，不影响任何配置与录像。',
    confirmText: '清空',
    danger: true,
  })
  if (!ok) return
  coversBusy.value = true
  try {
    await api.clearCovers()
    ui.toast({ message: '封面缓存已清空', kind: 'ok' })
    await loadCovers()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    coversBusy.value = false
  }
}

const kpis = computed<Kpi[]>(() => {
  const sv = store.sys
  const st = store.stats
  const roomsTotal = sv?.rooms_total ?? store.rooms.length
  const recording = sv?.rooms_recording ?? 0
  const live = sv?.rooms_live ?? 0
  const failed = sv?.rooms_failed ?? 0
  const memSub = store.load && store.load.mem_total ? `${fmtBytes(store.load.mem_used)} / ${fmtBytes(store.load.mem_total)}` : '采样中'
  return [
    { k: 'CPU', v: `${cpuPct.value}%`, c: cpuPct.value > 85 ? 'text-red-600' : cpuPct.value > 60 ? 'text-amber-600' : 'text-slate-800', sub: `主进程 ${(proc.value?.main_cpu ?? 0).toFixed(1)}%`},
    { k: '内存', v: `${memPct.value}%`, c: memPct.value > 85 ? 'text-red-600' : memPct.value > 60 ? 'text-amber-600' : 'text-slate-800', sub: memSub},
    {
      k: '缓存',
      v: fmtBytes((cache.value?.bytes ?? 0) + (covers.value?.bytes ?? 0)),
      c: 'text-indigo-600',
      sub: `${(cache.value?.files ?? 0) + (covers.value?.files ?? 0)} 个文件 · 点击查看`,
      hint: '点击查看与清理各类缓存',
      onClick: () => { cacheOpen.value = true; void loadCache(); void loadCovers() },
    },
    { k: '房间总数', v: roomsTotal, c: 'text-slate-800', sub: `并发上限 ${sv?.max_concurrent ?? '—'}`},
    { k: '正在录制', v: recording, c: recording ? 'text-green-600' : 'text-slate-500', sub: `活跃会话 ${st?.sessions.active ?? 0}`},
    { k: '在播', v: live, c: live ? 'text-emerald-600' : 'text-slate-500', sub: `离线 ${Math.max(0, roomsTotal - live)}`},
    { k: '失败房间', v: failed, c: failed ? 'text-red-600' : 'text-slate-500', sub: `暂停 ${sv?.rooms_paused ?? 0}`},
    { k: '运行时长', v: fmtUptime((sv?.uptime ?? 0) * 1000), c: 'text-slate-800', sub: `v${info.value?.version ?? '—'} · ${store.sseState}`},
  ]
})

const recKpis = computed(() => {
  const r = store.stats?.recordings
  const post = store.stats?.post
  return [
    { k: '录制总数', v: r?.total ?? 0, c: 'text-slate-800'},
    { k: '成功', v: r?.finished ?? 0, c: (r?.finished ?? 0) ? 'text-green-600' : 'text-slate-500'},
    { k: '累计大小', v: fmtBytes(r?.total_size ?? 0), c: 'text-slate-800'},
    { k: '累计时长', v: fmtDur((r?.total_duration ?? 0) * 1000), c: 'text-slate-800'},
    { k: '会话总数', v: store.stats?.sessions.total ?? 0, c: 'text-slate-800'},
    { k: '断流缺口', v: r?.total_gaps ?? 0, c: (r?.total_gaps ?? 0) ? 'text-amber-600' : 'text-slate-500'},
    { k: '后处理完成', v: post?.completed ?? 0, c: 'text-indigo-600'},
    { k: '后处理失败', v: post?.failed ?? 0, c: (post?.failed ?? 0) ? 'text-red-600' : 'text-slate-500'},
  ]
})


const proc = computed(() => store.load?.process ?? null)
const procRows = computed(() => {
  const p = proc.value
  if (!p) return []
  const pct = (v: number) => Math.min(100, Math.max(0, v))
  const bar = (v: number) => (v > 85 ? 'bg-red-500' : v > 60 ? 'bg-amber-500' : 'bg-blue-500')
  return [
    { k: '主进程 CPU', v: `${p.main_cpu.toFixed(1)}%`, w: `${pct(p.main_cpu)}%`, bar: bar(p.main_cpu)},
    { k: '主进程内存', v: fmtBytes(p.main_memory), w: `${pct((p.main_memory / Math.max(1, store.load?.mem_total ?? 1)) * 100)}%`, bar: 'bg-indigo-500'},
    { k: 'ffmpeg CPU', v: `${p.ffmpeg_cpu.toFixed(1)}%`, w: `${pct(p.ffmpeg_cpu)}%`, bar: bar(p.ffmpeg_cpu)},
    { k: 'ffmpeg 内存', v: fmtBytes(p.ffmpeg_memory), w: `${pct((p.ffmpeg_memory / Math.max(1, store.load?.mem_total ?? 1)) * 100)}%`, bar: 'bg-violet-500'},
  ]
})
function fmtDur(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000))
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const sec = total % 60
  const p = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${p(m)}:${p(sec)}` : `${m}:${p(sec)}`
}
function fmtUptime(ms: number): string {
  const s = Math.floor(ms / 1000)
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d > 0) return `${d} 天 ${h} 小时`
  if (h > 0) return `${h} 小时 ${m} 分`
  return `${m} 分`
}
async function refreshInfo(): Promise<void> {
  try {
    info.value = await api.info()
  } catch {
    info.value = null
  }
}


  return {
    info, refreshInfo, cpuPct, memPct, kpis, recKpis, proc, procRows,
    fmtDur, fmtUptime, cache, cacheBusy, cacheOpen, loadCache, clearCache,
    covers, coversBusy, loadCovers, clearCovers,
  }
}

type OverviewData = ReturnType<typeof createOverviewData>
let data: OverviewData | null = null

export function useOverviewData(): OverviewData {
  data ??= createOverviewData()
  return data
}
