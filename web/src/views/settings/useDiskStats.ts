// 磁盘水位（E-01）：多域多盘取最紧的一块，概览/存储共用。
import { computed } from 'vue'
import { useAppStore } from '../../stores/app'
import type { DiskEntry } from '../../api/types'

function createDiskStats() {
  const store = useAppStore()

// ---------------------------------------------------------------- 磁盘水位

function fmtBytes(n: number | undefined | null): string {
  if (n === undefined || n === null) return '—'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let v = n
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`
}
function usedPct(e: DiskEntry): number {
  return typeof e.used_pct === 'number' ? e.used_pct : 0
}
function levelOf(e: DiskEntry): string {
  return typeof e.level === 'string' ? e.level : 'ok'
}
/** 磁盘角色中文名：staging 暂存 / archive 归档，未知原样返回。 */
function roleLabel(role: string | undefined): string {
  if (role === 'staging') return '暂存目录'
  if (role === 'archive') return '归档目录'
  if (role === 'data') return '数据目录'
  return role || '磁盘'
}
function barCls(e: DiskEntry): string {
  const lv = levelOf(e)
  if (lv === 'stop') return 'bg-red-500'
  if (lv === 'warn') return 'bg-amber-500'
  return 'bg-blue-500'
}
// ---- 磁盘水位聚合（多域多盘取最紧的那块）
const primaryDisk = computed<DiskEntry | null>(() => {
  const list = store.disk
  if (!list.length) return null
  return list.find((d) => d.role === 'staging') ?? list[0]
})
const maxUsedPct = computed(() => {
  const list = store.disk
  if (!list.length) return 0
  return Math.max(...list.map((d) => usedPct(d)))
})
const diskBad = computed(() => !!store.sys?.disk_low || store.disk.some((d) => levelOf(d) === 'stop') || maxUsedPct.value >= 85)
const diskWarn = computed(() => !diskBad.value && (store.disk.some((d) => levelOf(d) === 'warn') || maxUsedPct.value >= 70))
const diskCls = computed(() => (diskBad.value ? 'text-red-600' : diskWarn.value ? 'text-amber-600' : 'text-green-600'))
const freeGB = computed(() => (primaryDisk.value?.free ?? 0) / 1073741824)
const totalGB = computed(() => (primaryDisk.value?.total ?? 0) / 1073741824)
const usedGB = computed(() => Math.max(0, totalGB.value - freeGB.value))

  return {
    fmtBytes, usedPct, levelOf, roleLabel, barCls,
    primaryDisk, maxUsedPct, diskBad, diskWarn, diskCls,
    freeGB, totalGB, usedGB,
  }
}

type DiskStats = ReturnType<typeof createDiskStats>
let stats: DiskStats | null = null

export function useDiskStats(): DiskStats {
  stats ??= createDiskStats()
  return stats
}
