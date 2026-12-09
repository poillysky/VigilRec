<!-- 主页面 2：文件管理（版式照搬 girlscam RecordsView）。
     三层下钻：平台 → 房间 → 文件。物理结构 `平台/主播/日期/文件`，
     聚合到房间层（parts[1]），日期层不进入房间名。
     数据源：VigilRec 的 /api/fs/list 逐层列举 + /api/artifacts 索引。 -->
<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { useAppStore } from '../stores/app'
import { api } from '../api/client'
import { describeError, ui } from '../stores/ui'
import type { ArtifactRecord, DirEntry } from '../api/types'

const store = useAppStore()

const root = ref<'archive' | 'staging'>('archive')
const loading = ref(false)
const q = ref('')

/** 扫描出的扁平文件表：rel 是相对根的路径，dir 是它所在目录（相对根）。 */
interface ScannedFile {
  rel: string
  dir: string
  name: string
  size: number
  mod: number
  abs: string
}
const files = ref<ScannedFile[]>([])
const roots = ref<string[]>([])

/** artifacts 索引：路径 → 记录，用于「删除」与「后处理」。
 * 后端存的是相对路径（`./media/archive/...`），而磁盘扫描给的是绝对路径，
 * 所以查找时按「去前导 ./ 后的后缀」兜底匹配（见 artifactOf）。 */
const artifactByPath = ref<Record<string, ArtifactRecord>>({})

/** 规格探测缓存：rel → 探测结果 | 'loading' | 'error'（照 girlscam RecordsView）。 */
type SpecInfo = { w: number | null; h: number | null; fps: number | null; bitrate: number | null; codec: string | null }
const specs = ref<Record<string, SpecInfo | 'loading' | 'error'>>({})

const openedPlatform = ref<string | null>(null)
const openedRoom = ref<string | null>(null)

function rootPath(): string {
  const key = root.value
  const hit = roots.value.find((r) => r.replace(/\/+$/, '').endsWith(`/${key}`))
  return hit ?? roots.value[0] ?? ''
}

function relOf(abs: string): string {
  const base = rootPath().replace(/\/+$/, '')
  return abs.startsWith(base + '/') ? abs.slice(base.length + 1) : abs
}

/** 递归列目录到日期层（最多 4 层），并发上限 4。 */
async function walk(): Promise<void> {
  loading.value = true
  try {
    const base = rootPath()
    if (!base) {
      files.value = []
      return
    }
    const out: ScannedFile[] = []
    const queue: { path: string; depth: number }[] = [{ path: base, depth: 0 }]
    const MAX_DEPTH = 4

    async function drain(): Promise<void> {
      while (queue.length) {
        const job = queue.shift()
        if (!job) return
        let listing
        try {
          listing = await api.fsList(job.path)
        } catch {
          continue
        }
        for (const e of listing.entries as DirEntry[]) {
          if (e.is_dir) {
            if (job.depth < MAX_DEPTH) queue.push({ path: e.path, depth: job.depth + 1 })
          } else {
            const rel = relOf(e.path)
            const parts = rel.split('/')
            out.push({
              rel,
              dir: parts.slice(0, -1).join('/'),
              name: e.name,
              size: e.size ?? 0,
              mod: e.mtime_ms ?? 0,
              abs: e.path,
            })
          }
        }
      }
    }
    await Promise.all([drain(), drain(), drain(), drain()])
    files.value = out
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    loading.value = false
  }
}

async function loadRoots(): Promise<void> {
  try {
    const listing = await api.fsList('.')
    roots.value = listing.roots ?? []
  } catch (e) {
    ui.err(describeError(e))
  }
}

async function loadArtifacts(): Promise<void> {
  try {
    const out = await api.listArtifacts(undefined, 500)
    const map: Record<string, ArtifactRecord> = {}
    for (const a of out.artifacts) map[a.path] = a
    artifactByPath.value = map
  } catch {
    artifactByPath.value = {}
  }
}

async function reload(): Promise<void> {
  await Promise.all([walk(), loadArtifacts()])
}

const cleaning = ref(false)

/** 一键清理 staging：空目录 + 无引用残骸（后端按会话引用与宽限期保护）。 */
async function cleanupStaging(): Promise<void> {
  const base = rootPath()
  if (!base) return
  const ok = await ui.confirmModal({
    title: '清理 staging 垃圾',
    message:
      '将删除未被任何会话引用的空目录、临时文件、0 字节残骸、孤儿索引与损坏碎片。正在录制或待合并的文件不会被动。',
    confirmText: '开始清理',
    danger: true,
  })
  if (!ok) return
  cleaning.value = true
  try {
    const r = await api.fsCleanup(base)
    ui.toast(
      `已清理 ${r.files} 个文件 / ${r.empty_dirs} 个空目录，释放 ${fmtBytes(r.bytes)}`,
      'ok',
    )
    if (r.errors.length) ui.warn(`有 ${r.errors.length} 项未能清理：${r.errors[0]}`)
    await walk()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    cleaning.value = false
  }
}

onMounted(async () => {
  await loadRoots()
  await reload()
})

// SSE 推来文件变化时防抖刷新，免手动点刷新。
let mediaTimer: ReturnType<typeof setTimeout> | null = null
watch(
  () => store.events.length,
  () => {
    if (loading.value) return
    if (mediaTimer) clearTimeout(mediaTimer)
    mediaTimer = setTimeout(() => void reload(), 800)
  },
)

const filtered = computed(() => {
  const kw = q.value.trim().toLowerCase()
  if (!kw) return files.value
  return files.value.filter(
    (f) => f.name.toLowerCase().includes(kw) || f.dir.toLowerCase().includes(kw),
  )
})

/** 物理结构 平台/主播/日期/... → 平台、房间。 */
function splitDir(d: string): { platform: string; room: string } {
  const parts = (d || '').split('/')
  return {
    platform: parts[0] || '(未分平台)',
    room: parts[1] || '(未分房间)',
  }
}

/** 归档根下的绝对路径。 */
function absUnderRoot(rel: string): string {
  return `${rootPath().replace(/\/+$/, '')}/${rel.replace(/^\/+/, '')}`
}

/**
 * 删除后的目录收尾：清掉目标目录里的 OS 垃圾与空目录；目标本身也空了就再清一层父目录。
 * 非索引文件会让目录保留，不误删。
 */
async function purgeEmptyShell(dirAbs: string): Promise<{ kept_files: number; removed_dirs: number } | null> {
  try {
    const p = await api.fsPurgeDir(dirAbs)
    if (p.kept_files === 0 && p.removed_dirs > 0) {
      const archiveRoot = rootPath().replace(/\/+$/, '')
      const parent = dirAbs.replace(/\/+$/, '').replace(/\/[^/]+$/, '')
      if (parent && parent !== archiveRoot && parent.startsWith(`${archiveRoot}/`)) {
        // 房间删空后平台目录可能变空壳，顺手收掉；失败不影响主流程。
        await api.fsPurgeDir(parent).catch(() => {})
      }
    }
    return p
  } catch (e) {
    ui.warn(`目录清理失败：${describeError(e)}`)
    return null
  }
}

const platforms = computed(() => {
  const map: Record<string, { files: ScannedFile[]; rooms: Set<string> }> = {}
  for (const f of filtered.value) {
    const { platform, room } = splitDir(f.dir)
    if (!map[platform]) map[platform] = { files: [], rooms: new Set() }
    map[platform].files.push(f)
    map[platform].rooms.add(room)
  }
  return Object.keys(map)
    .sort()
    .map((p) => {
      const arr = map[p].files
      return {
        platform: p,
        count: arr.length,
        rooms: map[p].rooms.size,
        size: arr.reduce((s, x) => s + x.size, 0),
      }
    })
})

const rooms = computed(() => {
  if (!openedPlatform.value) return []
  const map: Record<string, ScannedFile[]> = {}
  for (const f of filtered.value) {
    const { platform, room } = splitDir(f.dir)
    if (platform !== openedPlatform.value) continue
    if (!map[room]) map[room] = []
    map[room].push(f)
  }
  return Object.keys(map)
    .sort()
    .map((r) => {
      const arr = map[r].slice().sort((a, b) => b.mod - a.mod)
      return {
        platform: openedPlatform.value as string,
        room: r,
        dir: r === '(未分房间)' ? (openedPlatform.value as string) : `${openedPlatform.value}/${r}`,
        files: arr,
        count: arr.length,
        size: arr.reduce((s, x) => s + x.size, 0),
      }
    })
})

const currentRoom = computed(() => rooms.value.find((r) => r.room === openedRoom.value) || null)

const summary = computed(() => {
  let size = 0
  for (const f of files.value) size += f.size
  return { total: files.value.length, size }
})

function switchRoot(r: 'archive' | 'staging'): void {
  root.value = r
  openedPlatform.value = null
  openedRoom.value = null
  void reload()
}

function openPlatform(p: string): void {
  openedPlatform.value = p
  openedRoom.value = null
}
function openRoom(r: string): void {
  openedRoom.value = r
  void loadSpecs()
}
function backToPlatforms(): void {
  openedPlatform.value = null
  openedRoom.value = null
}
function backToRooms(): void {
  openedRoom.value = null
}

function fmtBytes(n: number | undefined): string {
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

function fmtTime(ms: number): string {
  if (!ms) return '—'
  const d = new Date(ms)
  const p = (n: number): string => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

/** 索引路径与磁盘绝对路径可能一个是相对、一个是绝对：先精确命中，再按后缀兜底。 */
function artifactOf(f: ScannedFile): ArtifactRecord | undefined {
  const hit = artifactByPath.value[f.abs]
  if (hit) return hit
  const abs = f.abs.replace(/^\/+/, '')
  for (const [p, a] of Object.entries(artifactByPath.value)) {
    const key = p.replace(/^\.?\//, '')
    if (abs === key || abs.endsWith('/' + key)) return a
  }
  return undefined
}

/** 并行探测当前房间内未缓存的文件的规格（并发 4，照 girlscam RecordsView）。 */
async function loadSpecs(): Promise<void> {
  const room = rooms.value.find((r) => r.room === openedRoom.value)
  if (!room) return
  const todo = room.files.filter((f) => !(f.rel in specs.value))
  if (!todo.length) return
  const base = rootPath()
  let idx = 0
  async function worker(): Promise<void> {
    while (idx < todo.length) {
      const f = todo[idx++]
      specs.value[f.rel] = 'loading'
      try {
        const info = await api.fsProbe(base, f.rel)
        const v = info.video
        specs.value[f.rel] = v
          ? { w: v.width, h: v.height, fps: v.fps, bitrate: info.bitrate ?? null, codec: v.codec }
          : 'error'
      } catch {
        specs.value[f.rel] = 'error'
      }
    }
  }
  await Promise.all([worker(), worker(), worker(), worker()])
}

/** 规格列文案：`WxH fps kbps`，探测中/失败有占位。 */
function specText(f: ScannedFile): string {
  const s = specs.value[f.rel]
  if (!s || s === 'loading') return '探测中…'
  if (s === 'error') return '—'
  const parts: string[] = []
  if (s.w && s.h) parts.push(`${s.w}×${s.h}`)
  if (s.fps) parts.push(`${s.fps.toFixed(0)}fps`)
  if (s.bitrate) parts.push(`${(s.bitrate / 1000).toFixed(0)}kbps`)
  return parts.join(' ') || '—'
}

async function delFile(f: ScannedFile): Promise<void> {
  const a = artifactOf(f)
  if (!a) {
    ui.warn('该文件不在成品索引中，只能到文件系统手动处理')
    return
  }
  const ok = await ui.confirmModal({
    title: '删除文件',
    message: `确定删除「${f.name}」？\n${f.abs}\n\n不可恢复。`,
    confirmText: '删除',
    danger: true,
  })
  if (!ok) return
  try {
    // 后端删文件后会自己清同级垃圾并向上收空目录，前端不再补刀。
    await api.deleteArtifact(a.id)
    ui.ok('已删除')
    await reload()
  } catch (e) {
    ui.err(describeError(e))
  }
}

async function delRoom(d: { dir: string; room: string; count: number }): Promise<void> {
  const targets = files.value.filter((f) => splitDir(f.dir).platform === openedPlatform.value && splitDir(f.dir).room === d.room)
  const deletable = targets.map(artifactOf).filter((a): a is ArtifactRecord => !!a)
  const abs = absUnderRoot(d.dir)
  if (deletable.length === 0) {
    // 没有任何索引内成品：目录里可能只剩 .DS_Store 之类的空壳，仍然尝试清理，
    // 否则会出现「删过一次后再点就只会提示手动处理」的死角。
    const p = await purgeEmptyShell(abs)
    if (!p) return
    if (p.kept_files > 0) {
      ui.warn(`目录里还有 ${p.kept_files} 个非索引文件，无法安全删除`)
    } else {
      ui.ok('文件夹已清理')
      openedRoom.value = null
      await reload()
    }
    return
  }
  const ok = await ui.confirmModal({
    title: '删除文件夹',
    message: `将删除「${d.room}」下 ${deletable.length} 个成品文件（共 ${d.count} 个文件，其中 ${d.count - deletable.length} 个不在索引中会被跳过）。不可恢复。`,
    confirmText: '删除',
    danger: true,
  })
  if (!ok) return
  try {
    for (const a of deletable) await api.deleteArtifact(a.id)
    // 成品删完后清掉目录里的 .DS_Store 等元数据与空目录，否则空壳会一直留着。
    // 非索引文件（未知媒体）不删，保留目录并提示。
    const p = await purgeEmptyShell(abs)
    if (p?.kept_files) {
      ui.warn(`已删除 ${deletable.length} 个成品；目录内还有 ${p.kept_files} 个非索引文件，文件夹保留`)
    } else if (p) {
      ui.ok(`已删除 ${deletable.length} 个文件，文件夹已清理`)
    }
    openedRoom.value = null
    await reload()
  } catch (e) {
    ui.err(describeError(e))
  }
}

/**
 * 删除平台：成品逐个删，再整棵平台目录收尾。
 * 不按可见文件枚举空壳——UI 看不到 .DS_Store，整树清才不会有残留空目录。
 */
async function delPlatform(p: { platform: string; count: number; rooms: number }): Promise<void> {
  const targets = files.value.filter((f) => splitDir(f.dir).platform === p.platform)
  const deletable = targets.map(artifactOf).filter((a): a is ArtifactRecord => !!a)
  const platformAbs = absUnderRoot(p.platform)
  if (deletable.length === 0) {
    const ok = await ui.confirmModal({
      title: '清理平台空壳',
      message:
        '该平台下没有索引内成品。将清理平台目录里的系统垃圾（.DS_Store 等）与空目录，非索引文件会保留。',
      confirmText: '清理',
      danger: true,
    })
    if (!ok) return
    const shell = await purgeEmptyShell(platformAbs)
    if (shell?.kept_files) {
      ui.warn(`该平台下还有 ${shell.kept_files} 个非索引文件，文件夹保留`)
    } else if (shell) {
      ui.ok('平台空壳已清理')
    }
    await reload()
    return
  }
  const ok = await ui.confirmModal({
    title: '删除平台',
    message: `将删除「${p.platform}」下 ${deletable.length} 个成品文件（共 ${p.count} 个文件）。不可恢复。`,
    confirmText: '删除',
    danger: true,
  })
  if (!ok) return
  try {
    for (const a of deletable) await api.deleteArtifact(a.id)
    const shell = await purgeEmptyShell(platformAbs)
    if (shell?.kept_files) {
      ui.warn(`已删除 ${deletable.length} 个成品；平台内还有 ${shell.kept_files} 个非索引文件，文件夹保留`)
    } else if (shell) {
      ui.ok(`已删除 ${deletable.length} 个文件，空目录已清理`)
    }
    openedPlatform.value = null
    openedRoom.value = null
    await reload()
  } catch (e) {
    ui.err(describeError(e))
  }
}

async function rerun(f: ScannedFile): Promise<void> {
  const a = artifactOf(f)
  if (!a) {
    ui.warn('该文件不在成品索引中，无法提交后处理')
    return
  }
  try {
    await api.postArtifact(a.id)
    ui.ok('已提交后处理')
  } catch (e) {
    ui.err(describeError(e))
  }
}

/** 浏览器原生能直接播的容器（ts/flv/mkv 多数浏览器不支持，只给下载）。 */
function isPlayable(f: ScannedFile): boolean {
  const ext = f.name.split('.').pop()?.toLowerCase() ?? ''
  return ['mp4', 'm4v', 'webm', 'mov'].includes(ext)
}

const playing = ref<{ url: string; poster: string; title: string } | null>(null)

function play(f: ScannedFile): void {
  const a = artifactOf(f)
  if (!a) {
    ui.warn('该文件不在成品索引中，无法播放')
    return
  }
  playing.value = {
    url: api.artifactStreamUrl(a.id),
    poster: api.artifactThumbUrl(a.id),
    title: f.name,
  }
}

function thumbOf(f: ScannedFile): string {
  const a = artifactOf(f)
  return a ? api.artifactThumbUrl(a.id) : ''
}

/** 抽帧失败/非视频时不展示裂图。 */
function hideThumb(e: Event): void {
  const el = e.target as HTMLImageElement
  el.style.display = 'none'
}
</script>

<template>
  <div class="max-w-6xl mx-auto w-full">
    <!-- 顶部汇总 -->
    <div class="grid grid-cols-2 gap-3 mb-4">
      <div class="card border p-4 flex items-center gap-3">
        <span class="w-10 h-10 rounded-xl bg-indigo-50 flex items-center justify-center shrink-0 text-xl select-none">🎬</span>
        <div class="min-w-0">
          <div class="text-xs text-slate-500">实际文件数</div>
          <div class="text-2xl font-semibold text-slate-800 leading-tight">{{ summary.total }}</div>
        </div>
      </div>
      <div class="card border p-4 flex items-center gap-3">
        <span class="w-10 h-10 rounded-xl bg-emerald-50 flex items-center justify-center shrink-0 text-xl select-none">💾</span>
        <div class="min-w-0">
          <div class="text-xs text-slate-500">占用空间</div>
          <div class="text-2xl font-semibold text-slate-800 leading-tight">{{ fmtBytes(summary.size) }}</div>
        </div>
      </div>
    </div>

    <!-- 工具条 -->
    <div class="card border overflow-hidden mb-4">
      <div class="card-head flex items-center gap-2 px-4 py-2.5">
        <span class="w-1 h-3.5 rounded-full bg-sky-500"></span>
        <span class="text-xs font-semibold text-slate-700">浏览与筛选</span>
      </div>
      <div class="flex gap-3 items-center p-3 flex-wrap">
        <div class="inline-flex rounded-[9px] border border-slate-200/70 p-0.5 bg-slate-100/60">
          <button
            type="button"
            class="px-3 py-1 rounded-md text-sm font-medium transition"
            :class="root === 'archive' ? 'bg-white text-slate-900 shadow-[0_1px_2px_rgba(15,23,42,0.10)]' : 'text-slate-500 hover:text-slate-700'"
            @click="switchRoot('archive')"
          >
            归档 archive
          </button>
          <button
            type="button"
            class="px-3 py-1 rounded-md text-sm font-medium transition"
            :class="root === 'staging' ? 'bg-white text-slate-900 shadow-[0_1px_2px_rgba(15,23,42,0.10)]' : 'text-slate-500 hover:text-slate-700'"
            @click="switchRoot('staging')"
          >
            录制中 staging
          </button>
        </div>
        <input
          v-model="q"
          placeholder="搜索文件名 / 房间"
          class="flex-1 min-w-[200px] px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200"
        />
        <button
          type="button"
          class="px-3 py-2 rounded-lg border border-blue-300 text-blue-600 text-sm hover:bg-blue-50 disabled:opacity-50"
          :disabled="loading"
          @click="reload"
        >
          {{ loading ? '扫描中…' : '刷新' }}
        </button>
        <button
          v-if="root === 'staging'"
          type="button"
          class="px-3 py-2 rounded-lg border border-rose-300 text-rose-600 text-sm hover:bg-rose-50 disabled:opacity-50"
          :disabled="cleaning || loading"
          @click="cleanupStaging"
        >
          {{ cleaning ? '清理中…' : '清理垃圾' }}
        </button>
      </div>
    </div>

    <!-- 面包屑 -->
    <div v-if="openedPlatform || platforms.length" class="text-xs text-slate-500 mb-3 px-1 flex items-center gap-1">
      <button
        type="button"
        :class="openedPlatform ? 'text-blue-600 hover:underline' : 'text-slate-700 font-medium'"
        @click="backToPlatforms"
      >
        平台
      </button>
      <template v-if="openedPlatform">
        <span class="text-slate-400">/</span>
        <button
          type="button"
          :class="openedRoom ? 'text-blue-600 hover:underline' : 'text-slate-700 font-medium'"
          @click="backToRooms"
        >
          {{ openedPlatform }}
        </button>
      </template>
      <template v-if="openedRoom">
        <span class="text-slate-400">/</span>
        <span class="text-slate-700 font-medium">{{ openedRoom }}</span>
      </template>
    </div>

    <!-- 第一层：平台 -->
    <div v-if="!openedPlatform" class="space-y-2">
      <div
        v-for="p in platforms"
        :key="p.platform"
        role="button"
        class="card w-full flex items-center gap-3 px-4 py-3 border hover:border-blue-300 hover:bg-blue-50/40 transition cursor-pointer"
        @click="openPlatform(p.platform)"
      >
        <span class="w-8 h-8 rounded-lg bg-indigo-50 text-indigo-500 flex items-center justify-center text-lg">🗂</span>
        <div class="font-semibold text-slate-800 text-sm">{{ p.platform }}</div>
        <div class="ml-auto text-xs text-slate-500 whitespace-nowrap">
          {{ p.rooms }} 个房间 · {{ p.count }} 个文件 · {{ fmtBytes(p.size) }}
        </div>
        <button
          type="button"
          class="ml-2 px-2 py-1 rounded-md text-xs border border-red-200 text-red-600 hover:bg-red-50"
          @click.stop="delPlatform(p)"
        >
          删除
        </button>
        <span class="text-slate-400 text-lg">›</span>
      </div>
    </div>

    <!-- 第二层：房间 -->
    <div v-else-if="!openedRoom" class="space-y-2">
      <div
        v-for="r in rooms"
        :key="r.room"
        role="button"
        class="card w-full flex items-center gap-3 px-4 py-3 border hover:border-blue-300 hover:bg-blue-50/40 transition cursor-pointer"
        @click="openRoom(r.room)"
      >
        <span class="w-8 h-8 rounded-lg bg-blue-50 text-blue-500 flex items-center justify-center text-lg">📁</span>
        <div class="font-semibold text-slate-800 text-sm truncate">{{ r.room }}</div>
        <div class="ml-auto text-xs text-slate-500 whitespace-nowrap">
          {{ r.count }} 个文件 · {{ fmtBytes(r.size) }}
        </div>
        <span class="text-slate-400 text-lg">›</span>
        <button
          type="button"
          title="删除整个文件夹"
          class="ml-1 px-2 py-1 rounded-md text-xs border border-red-200 text-red-600 hover:bg-red-50"
          @click.stop="delRoom(r)"
        >
          删除
        </button>
      </div>
      <div v-if="!rooms.length" class="py-12 text-center text-slate-500 text-sm">该平台下暂无房间</div>
    </div>

    <!-- 第三层：文件 -->
    <div v-else class="card border overflow-hidden">
      <div class="card-head flex items-center gap-2 px-4 py-2.5 border-b">
        <button type="button" class="text-blue-600 hover:text-blue-700 text-sm" @click="backToRooms">‹ 返回</button>
        <span class="w-1 h-3.5 rounded-full bg-blue-500"></span>
        <span class="font-semibold text-slate-800 text-sm">{{ currentRoom?.room }}</span>
        <span class="ml-auto text-xs text-slate-500">
          {{ currentRoom?.count }} 个文件 · {{ fmtBytes(currentRoom?.size || 0) }}
        </span>
        <button
          type="button"
          class="ml-2 px-2 py-1 rounded-md text-xs border border-red-200 text-red-600 hover:bg-red-50"
          @click="delRoom(currentRoom!)"
        >
          删除文件夹
        </button>
      </div>
      <table class="w-full text-sm">
        <thead class="table-head text-left">
          <tr>
            <th class="px-4 py-2 font-medium">文件名</th>
            <th class="px-3 py-2 font-medium text-center w-28">大小</th>
            <th class="px-3 py-2 font-medium text-center w-52">规格</th>
            <th class="px-3 py-2 font-medium text-center w-32">索引</th>
            <th class="px-3 py-2 font-medium text-center w-44">修改时间</th>
            <th class="px-3 py-2 font-medium text-center w-40">操作</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="f in currentRoom?.files || []"
            :key="f.rel"
            class="border-t border-slate-100 hover:bg-slate-50/60"
          >
            <td class="px-4 py-2 text-slate-700 font-mono text-xs break-all">
              <div class="flex items-center gap-2">
                <img
                  v-if="artifactOf(f)"
                  :src="thumbOf(f)"
                  alt=""
                  loading="lazy"
                  class="w-16 h-9 rounded border border-slate-200 object-cover shrink-0 bg-slate-100"
                  @error="hideThumb"
                />
                <span>{{ f.name }}</span>
              </div>
            </td>
            <td class="px-3 py-2 text-center font-mono text-xs whitespace-nowrap">{{ fmtBytes(f.size) }}</td>
            <td class="px-3 py-2 text-center font-mono text-xs text-slate-600 whitespace-nowrap">{{ specText(f) }}</td>
            <td class="px-3 py-2 text-center text-xs whitespace-nowrap">
              <span v-if="artifactOf(f)" class="px-1.5 py-0.5 rounded bg-emerald-50 text-emerald-600">
                已入库
              </span>
              <span v-else class="px-1.5 py-0.5 rounded bg-slate-100 text-slate-500">未入库</span>
            </td>
            <td class="px-3 py-2 text-center font-mono text-xs text-slate-500 whitespace-nowrap">
              {{ fmtTime(f.mod) }}
            </td>
            <td class="px-3 py-2 text-center whitespace-nowrap">
              <button
                v-if="artifactOf(f) && isPlayable(f)"
                type="button"
                class="px-2 py-1 rounded-md text-xs border border-emerald-200 text-emerald-600 hover:bg-emerald-50 mr-1"
                @click="play(f)"
              >
                播放
              </button>
              <button
                type="button"
                class="px-2 py-1 rounded-md text-xs border border-blue-200 text-blue-600 hover:bg-blue-50 mr-1"
                @click="rerun(f)"
              >
                后处理
              </button>
              <button
                type="button"
                class="px-2 py-1 rounded-md text-xs border border-red-200 text-red-600 hover:bg-red-50"
                @click="delFile(f)"
              >
                删除
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </div>

    <div
      v-if="!platforms.length && !loading && !openedPlatform"
      class="py-16 text-center text-slate-500 text-sm"
    >
      该目录下暂无文件
    </div>

    <Teleport to="body">
      <div
        v-if="playing"
        class="fixed inset-0 z-50 bg-black/70 flex items-center justify-center p-4"
        @click.self="playing = null"
      >
        <div class="bg-white rounded-xl overflow-hidden w-full max-w-4xl shadow-2xl">
          <div class="flex items-center gap-3 px-4 py-2.5 border-b border-slate-200">
            <span class="text-sm font-medium text-slate-800 truncate flex-1">{{ playing.title }}</span>
            <button
              type="button"
              class="px-2.5 py-1 rounded-md text-xs border border-slate-300 text-slate-600 hover:bg-slate-100"
              @click="playing = null"
            >
              关闭
            </button>
          </div>
          <video
            :src="playing.url"
            :poster="playing.poster"
            controls
            autoplay
            class="w-full max-h-[75vh] bg-black"
          ></video>
        </div>
      </div>
    </Teleport>
  </div>
</template>
