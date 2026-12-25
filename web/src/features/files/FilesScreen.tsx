'use client'

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { ChevronRight, FileVideo, FolderMinus, Loader2, Play, RefreshCw, Search, Trash2, Wand2, X } from 'lucide-react'
import { api } from '@/lib/api/client'
import type { ArtifactRecord, DirEntry, FsProbeResult } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { AppPush } from '@/components/ui/AppPush'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { BackButton } from '@/components/ui/BackButton'
import { EmptyState } from '@/components/ui/EmptyState'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { useTabPaneVisible, type TabRoute } from '@/shell'
import { makeHref } from '@/shell/nav/urlNav'
import { usePageHistory, useTabLocation, useTabUrlSync } from '@/shell/nav/useTabHistory'
import { cn } from '@/lib/utils'
import folderIcon from '@/assets/folder.png'

const FILES_TAB: TabRoute = '/files'
const FILES_ROOT_HREF = makeHref(FILES_TAB)

/**
 * 当前目录静默轮询间隔（兜底）。
 *
 * 新成品归档 / 新录制开始有 SSE 事件会立即刷新，进页面与回前台也会立即刷新；
 * 轮询只兜底那些没有事件通知的变化（例如手动往目录里放文件）。
 */
const DIR_AUTO_REFRESH_MS = 3000

/** 会改变目录内容的事件：收到即刷新当前目录，不等轮询。 */
const DIR_TOUCHING_EVENTS = new Set([
  'artifact.created',
  'artifact.merged',
  'artifact.remuxed',
  'room.recording.start',
])

/** 目录项是否完全一致：静默轮询结果不变时复用旧数组，避免无谓重渲染。 */
function sameEntries(a: DirEntry[], b: DirEntry[]): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    const x = a[i]
    const y = b[i]
    if (
      x.path !== y.path ||
      x.name !== y.name ||
      x.is_dir !== y.is_dir ||
      x.size !== y.size ||
      x.mtime_ms !== y.mtime_ms
    ) {
      return false
    }
  }
  return true
}

type RootKey = 'archive' | 'staging'
type Stack =
  | { kind: 'dir'; root: RootKey; segments: string[] }
  | { kind: 'file'; root: RootKey; segments: string[]; path: string; name: string }

function stackHref(s: Stack): string {
  const segments = s.kind === 'dir' ? s.segments : s.segments
  return makeHref(FILES_TAB, [s.root, ...segments], s.kind === 'file' ? { f: s.path } : {})
}

/**
 * 主页面 2：文件管理（平台 → 房间 → 日期 → 录像）。
 *
 * 路径规则对齐后端 fsguard：空路径 = 默认根（不能传 `/`），子项一律用
 * `DirEntry.path` 绝对路径回传，避免自己拼路径踩到越界校验。
 */
export function FilesScreen() {
  const [roots, setRoots] = useState<string[]>([])
  const [archiveRoot, setArchiveRoot] = useState('')
  const [stagingRoots, setStagingRoots] = useState<string[]>([])
  const [stack, setStack] = useState<Stack>({ kind: 'dir', root: 'archive', segments: [] })
  const [entries, setEntries] = useState<DirEntry[]>([])
  const entriesRef = useRef<DirEntry[]>([])
  const [currentPath, setCurrentPath] = useState('')
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const loadSeqRef = useRef(0)
  const [q, setQ] = useState('')
  /** 逐文件规格缓存：rel → 文本 / 'loading' / 'error' */
  const [specs, setSpecs] = useState<Record<string, string>>({})
  /** 成品索引：按绝对路径匹配，给文件行取缩略图 id。 */
  const [artifacts, setArtifacts] = useState<ArtifactRecord[]>([])
  /** 缩略图真实宽高比缓存：绝对路径 → w/h，按原视频比例展示（竖的竖、横的横）。 */
  const [thumbRatios, setThumbRatios] = useState<Record<string, number>>({})
  const [deletingDir, setDeletingDir] = useState(false)
  const [confirmDir, setConfirmDir] = useState<DirEntry | null>(null)
  const [deletingFile, setDeletingFile] = useState(false)
  const [confirmFile, setConfirmFile] = useState<DirEntry | null>(null)
  const [cleaning, setCleaning] = useState(false)
  /** 最近一次成功加载的目录栈：loadDir 失败时用它回滚地址栈。 */
  const lastGoodStack = useRef<Stack>({ kind: 'dir', root: 'archive', segments: [] })
  const { toast } = useOverlay()

  const basePath = useMemo(() => {
    if (stack.root === 'archive') {
      if (archiveRoot) return archiveRoot
      return roots.find((r) => r.replace(/\/+$/, '').endsWith('/archive')) ?? roots[0] ?? ''
    }
    if (stagingRoots.length > 0) return stagingRoots[0]
    return roots.find((r) => r.replace(/\/+$/, '').endsWith('/staging')) ?? roots[0] ?? ''
  }, [archiveRoot, stagingRoots, roots, stack.root])

  const href = stackHref(stack)
  useTabUrlSync(FILES_TAB, href)
  useTabLocation(FILES_TAB, (route) => {
    const [root, ...rest] = route.segments
    const key: RootKey = root === 'staging' ? 'staging' : 'archive'
    const file = route.query.get('f')
    if (file) {
      const fileName = file.split('/').pop()
      setStack({
        kind: 'file',
        root: key,
        segments: rest,
        path: file,
        name: fileName || rest[rest.length - 1] || '录像',
      })
    } else {
      setStack({ kind: 'dir', root: key, segments: rest })
    }
    setQ('')
  })
  const history = usePageHistory(FILES_TAB, FILES_ROOT_HREF, () =>
    setStack({ kind: 'dir', root: 'archive', segments: [] }),
  )

  const loadDir = useCallback(
    async (path: string, key: RootKey, segments: string[], opts?: { silent?: boolean }) => {
      const silent = opts?.silent === true
      const seq = ++loadSeqRef.current
      if (!silent) setLoading(true)
      try {
        const out = await api.fsList(path)
        if (seq !== loadSeqRef.current) return
        setCurrentPath(out.path)
        if (out.roots?.length) setRoots(out.roots)
        if (out.archive_root) setArchiveRoot(out.archive_root)
        if (out.staging_roots?.length) setStagingRoots(out.staging_roots)
        const nextEntries = out.entries
          .filter((e) => !e.name.startsWith('.') && !e.name.endsWith('.idx'))
          .sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name))
        const changed = !sameEntries(entriesRef.current, nextEntries)
        if (changed) {
          entriesRef.current = nextEntries
          setEntries(nextEntries)
        }
        lastGoodStack.current = { kind: 'dir', root: key, segments }
        if (!path && !silent) setStack({ kind: 'dir', root: key, segments })
        // 每次进目录都刷新成品索引：新录完的成品要能马上匹配到 id 取缩略图，
        // 不能只在挂载时拉一次（否则要手动刷新页面）；静默轮询仅在目录有变化时拉。
        if (!silent || changed) {
          void api
            .listArtifacts(undefined, 2000)
            .then((out) => setArtifacts(out.artifacts))
            .catch(() => undefined)
        }
      } catch (e) {
        if (seq !== loadSeqRef.current) return
        if (silent) return
        // 列目录失败：把地址栈退回上一个成功加载的目录，否则面包屑是失败路径、
        // 列表却还是旧目录的内容（地址栏也跟着新 stack 走）。
        setStack(lastGoodStack.current)
        toast((e as Error).message, 'error')
      } finally {
        // 以最新一次请求为准收 loading：静默刷新若顶掉了在途的非静默请求，
        // 也要在这里收掉 loading，否则轮询 effect 会因为 loading 恒真而永不启动。
        if (seq === loadSeqRef.current) setLoading(false)
      }
    },
    [toast],
  )

  /** 立即静默刷新当前目录：进页面 / 回前台 / 新成品归档时调用，不等 3s 轮询。 */
  const refreshCurrent = useCallback(() => {
    if (stack.kind !== 'dir' || !basePath || !currentPath) return
    const path = [basePath.replace(/\/+$/, ''), ...stack.segments].filter(Boolean).join('/')
    if (path !== currentPath) return
    void loadDir(path, stack.root, stack.segments, { silent: true })
  }, [basePath, currentPath, loadDir, stack])

  // 首次：先拿根配置（archive/staging 绝对路径与白名单），具体目录由下方 stack 同步 effect 加载。
  useEffect(() => {
    let alive = true
    const seq = ++loadSeqRef.current
    void (async () => {
      try {
        const out = await api.fsList('')
        if (!alive || seq !== loadSeqRef.current) return
        const rootsList = out.roots ?? []
        setRoots(rootsList)
        const ar =
          out.archive_root ||
          rootsList.find((r) => r.replace(/\/+$/, '').endsWith('/archive')) ||
          ''
        const sr =
          out.staging_roots?.length
            ? out.staging_roots
            : rootsList.filter((r) => r.replace(/\/+$/, '').endsWith('/staging'))
        setArchiveRoot(ar)
        setStagingRoots(sr)
        // 没有可浏览根时直接回落空态；否则保持 loading，由 stack 同步 effect 拉目标目录。
        if (!ar && sr.length === 0) {
          setCurrentPath(out.path)
          const nextEntries = out.entries
            .filter((e) => !e.name.startsWith('.') && !e.name.endsWith('.idx'))
            .sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name))
          entriesRef.current = nextEntries
          setEntries(nextEntries)
          setLoading(false)
        }
      } catch (e) {
        if (!alive || seq !== loadSeqRef.current) return
        setLoading(false)
        toast((e as Error).message, 'error')
      }
    })()
    return () => {
      alive = false
    }
  }, [toast])

  // 成品索引：文件行靠它匹配 artifact id 取首帧缩略图。
  // 首次挂载 + 切回本 Tab 时各刷新一次，避免列表常驻导致索引过期。
  const paneVisible = useTabPaneVisible()
  useEffect(() => {
    if (!paneVisible) return
    void api
      .listArtifacts(undefined, 2000)
      .then((out) => setArtifacts(out.artifacts))
      .catch(() => undefined)
  }, [paneVisible])

  // 切回本 Tab（含首次进入）立即重新列一次当前目录：之前只等 3s 轮询，
  // 刚归档的文件夹要等下一拍才出现，看起来像「没刷新」。
  const wasVisibleRef = useRef(false)
  useEffect(() => {
    if (paneVisible && !wasVisibleRef.current) refreshCurrent()
    wasVisibleRef.current = paneVisible
  }, [paneVisible, refreshCurrent])

  // 后台/锁屏期间定时器会被系统节流，回到前台立即补一次刷新。
  useEffect(() => {
    const wake = (): void => {
      if (document.visibilityState === 'hidden') return
      refreshCurrent()
    }
    document.addEventListener('visibilitychange', wake)
    window.addEventListener('focus', wake)
    window.addEventListener('pageshow', wake)
    window.addEventListener('online', wake)
    return () => {
      document.removeEventListener('visibilitychange', wake)
      window.removeEventListener('focus', wake)
      window.removeEventListener('pageshow', wake)
      window.removeEventListener('online', wake)
    }
  }, [refreshCurrent])

  // 新成品归档 / 新录制开始的 SSE 事件到达时立即刷新当前目录（事件驱动优先于轮询）。
  const seenEventSeqRef = useRef(0)
  useEffect(() => {
    const events = useAppStore.getState().events
    seenEventSeqRef.current = events[events.length - 1]?.seq ?? 0
    return useAppStore.subscribe((state) => {
      const last = state.events[state.events.length - 1]
      if (!last || last.seq <= seenEventSeqRef.current) return
      let hit = false
      for (let i = state.events.length - 1; i >= 0; i -= 1) {
        const ev = state.events[i]
        if (ev.seq <= seenEventSeqRef.current) break
        if (DIR_TOUCHING_EVENTS.has(ev.message_key)) {
          hit = true
          break
        }
      }
      seenEventSeqRef.current = last.seq
      if (hit) refreshCurrent()
    })
  }, [refreshCurrent])

  // 地址栏变化（返回/前进/深链）→ 重新列目录。
  // setState 由「地址栏这个外部状态」驱动，是订阅外部系统的正当用法，
  // 不是渲染期副作用；关掉这条启发式规则。
  useEffect(() => {
    if (stack.kind !== 'dir') return
    if (!basePath) return
    const path = [basePath.replace(/\/+$/, ''), ...stack.segments].filter(Boolean).join('/')
    if (path === currentPath) return
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void loadDir(path, stack.root, stack.segments)
  }, [basePath, currentPath, loadDir, stack])

  // 当前目录静默轮询：录制刚开始生成的平台/房间/日期目录（以及暂存里的新文件）
  // 自动出现在列表里，不再需要手动刷新整个页面；轮询失败不弹错、不退栈。
  useEffect(() => {
    if (!paneVisible || loading || stack.kind !== 'dir' || !basePath || !currentPath) return
    const path = [basePath.replace(/\/+$/, ''), ...stack.segments].filter(Boolean).join('/')
    if (path !== currentPath) return
    const timer = window.setInterval(() => {
      void loadDir(path, stack.root, stack.segments, { silent: true })
    }, DIR_AUTO_REFRESH_MS)
    return () => window.clearInterval(timer)
  }, [paneVisible, loading, stack, basePath, currentPath, loadDir])

  // 逐文件规格探测（只探当前目录前 12 个，串行避免打爆 ffprobe）
  useEffect(() => {
    if (!currentPath) return
    // `…` 视为未完成：目录重载/取消后允许重新探测，避免永久卡在加载态。
    const files = entries
      .filter((e) => !e.is_dir && (specs[e.path] === undefined || specs[e.path] === '…'))
      .slice(0, 12)
    if (!files.length) return
    let cancelled = false
    void (async () => {
      for (const f of files) {
        if (cancelled) break
        setSpecs((prev) => ({ ...prev, [f.path]: '…' }))
        try {
          const p = await api.fsProbe(currentPath, f.name)
          const parts = [
            p.video?.width && p.video?.height ? `${p.video.width}×${p.video.height}` : null,
            p.video?.fps ? `${Math.round(p.video.fps)}fps` : null,
            p.duration ? fmtDuration(p.duration) : null,
            p.video?.codec,
          ].filter(Boolean)
          if (!cancelled) {
            setSpecs((prev) => ({ ...prev, [f.path]: parts.join(' · ') || '—' }))
          }
        } catch {
          if (!cancelled) {
            setSpecs((prev) => ({ ...prev, [f.path]: '—' }))
          }
        }
      }
    })()
    return () => {
      cancelled = true
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [currentPath, entries, stack.root])

  const artifactByEntry = useMemo(() => {
    const map = new Map<string, ArtifactRecord>()
    for (const e of entries) {
      if (e.is_dir) continue
      const hit = matchArtifact(artifacts, e.path)
      if (hit) map.set(e.path, hit)
    }
    return map
  }, [artifacts, entries])

  /** 文件缩略图宽度：高度固定 40px，宽度跟真实宽高比走（限制在 24–96px）。 */
  function thumbWidthFor(path: string): number {
    const ratio = thumbRatios[path]
    if (!ratio || !Number.isFinite(ratio)) return 56
    return Math.max(24, Math.min(96, Math.round(40 * ratio)))
  }

  function goDir(next: Stack): void {
    setQ('')
    setStack(next)
    history.push(stackHref(next))
  }

  /** 跳到当前根下的第 index 层（0 = 根）。 */
  function goto(index: number): void {
    const nextSegments = stack.segments.slice(0, index)
    goDir({ kind: 'dir', root: stack.root, segments: nextSegments })
  }

  /** 手动清理 staging：无引用残骸 + 空目录。 */
  async function cleanStaging(): Promise<void> {
    setCleaning(true)
    try {
      const r = await api.fsCleanup(basePath)
      const base = `已清理 ${r.files} 个文件（${(r.bytes / 1024 ** 2).toFixed(0)} MB）、${r.empty_dirs} 个空目录`
      if (r.errors?.length) toast(`${base}，但有 ${r.errors.length} 项失败`, 'warn')
      else toast(base, 'success')
      await loadDir(basePath, stack.root, [])
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setCleaning(false)
    }
  }

  /** 递归列目录（最多 3 层），给「整房间/整平台删除」找全部索引内成品。 */
  async function walk(base: string, depth = 0): Promise<DirEntry[]> {
    const out: DirEntry[] = []
    let listing
    try {
      listing = await api.fsList(base)
    } catch {
      return out
    }
    for (const e of listing.entries) {
      if (e.name.startsWith('.') || e.name.endsWith('.idx')) continue
      out.push(e)
      if (e.is_dir && depth < 3) out.push(...(await walk(e.path, depth + 1)))
    }
    return out
  }

  /** 删目录里的系统垃圾与空目录（非索引文件保留）。 */
  const purgeShell = useCallback(async (dirAbs: string) => {
    try {
      const p = await api.fsPurgeDir(dirAbs)
      // 房间删空后平台目录可能变空壳，顺手收一层
      if (p.kept_files === 0 && p.removed_dirs > 0) {
        const parent = dirAbs.replace(/\/+$/, '').replace(/\/[^/]+$/, '')
        if (parent && parent !== basePath.replace(/\/+$/, '') && parent.startsWith(`${basePath.replace(/\/+$/, '')}/`)) {
          await api.fsPurgeDir(parent).catch(() => undefined)
        }
      }
      return p
    } catch {
      return null
    }
  }, [basePath])

  /** 删除指定文件夹下的全部索引内成品，再清空壳。 */
  async function deleteDir(target: DirEntry): Promise<void> {
    const dirAbs = target.path
    if (!dirAbs) return
    setDeletingDir(true)
    try {
      const [all, artifacts] = await Promise.all([walk(dirAbs), api.listArtifacts(undefined, 2000)])
      const byPath = new Map<string, ArtifactRecord>()
      for (const a of artifacts.artifacts) byPath.set(a.path.replace(/^\.?\//, ''), a)
      let deleted = 0
      const failures: string[] = []
      for (const e of all) {
        if (e.is_dir) continue
        const rel = e.path.replace(/^\/+/, '')
        const found =
          byPath.get(rel) ??
          [...byPath.entries()].find(([k]) => rel === k || rel.endsWith(`/${k}`))?.[1]
        try {
          if (found) {
            try {
              await api.deleteArtifact(found.id)
            } catch (err) {
              const msg = (err as Error).message
              if (!msg.includes('成品不存在')) throw err
              await api.fsDelete(e.path)
            }
          } else {
            // 索引里没有这条文件（历史删除残留 / 手工放入）：按路径直接删。
            await api.fsDelete(e.path)
          }
          deleted += 1
        } catch (err) {
          const msg = (err as Error).message
          if (msg.includes('文件不存在')) {
            deleted += 1
          } else {
            failures.push(`${e.name}: ${msg}`)
          }
        }
      }
      const p = await purgeShell(dirAbs)
      if (failures.length > 0) {
        toast(`已删除 ${deleted} 个，${failures.length} 个失败：${failures[0]}`, 'error')
      } else if (p && p.kept_files > 0) {
        toast(`已删除 ${deleted} 个文件；目录里还有 ${p.kept_files} 个非视频文件，文件夹保留`, 'warn')
      } else {
        toast(`已删除 ${deleted} 个文件，文件夹已清理`, 'success')
      }
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      // 成功或中途失败都刷新当前目录，避免已删除文件仍留在界面上。
      await loadDir(currentPath, stack.root, stack.kind === 'dir' ? stack.segments : [])
      setDeletingDir(false)
      setConfirmDir(null)
    }
  }

  function switchRoot(key: RootKey): void {
    const base =
      key === 'archive'
        ? archiveRoot ||
          roots.find((r) => r.replace(/\/+$/, '').endsWith('/archive')) ||
          ''
        : stagingRoots[0] ||
          roots.find((r) => r.replace(/\/+$/, '').endsWith('/staging')) ||
          ''
    if (!base) {
      toast(`未配置${key === 'archive' ? '归档' : '暂存'}目录`, 'warn')
      return
    }
    goDir({ kind: 'dir', root: key, segments: [] })
  }

  async function refreshNow(): Promise<void> {
    if (refreshing || !currentPath || stack.kind !== 'dir') return
    setRefreshing(true)
    try {
      await loadDir(currentPath, stack.root, stack.segments, { silent: true })
    } finally {
      setRefreshing(false)
    }
  }

  /** 删除单个文件：索引内成品走成品删除，非索引/异常文件按路径兜底删除。 */
  async function deleteFile(target: DirEntry): Promise<void> {
    setDeletingFile(true)
    try {
      const artifact = artifactByEntry.get(target.path) ?? matchArtifact(artifacts, target.path)
      const deleteByPath = async (): Promise<void> => {
        try {
          await api.fsDelete(target.path)
        } catch (err) {
          if (!(err as Error).message.includes('文件不存在')) throw err
        }
      }
      if (!artifact) {
        await deleteByPath()
      } else {
        try {
          await api.deleteArtifact(artifact.id)
        } catch (err) {
          if (!(err as Error).message.includes('成品不存在')) throw err
          await deleteByPath()
        }
      }
      toast('已删除', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      await loadDir(currentPath, stack.root, stack.kind === 'dir' ? stack.segments : [])
      setDeletingFile(false)
      setConfirmFile(null)
    }
  }

  function enter(e: DirEntry): void {
    if (e.is_dir) {
      const next: Stack = {
        kind: 'dir',
        root: stack.root,
        segments: [...(stack.kind === 'dir' ? stack.segments : []), e.name],
      }
      goDir(next)
      return
    }
    const segments = stack.kind === 'dir' ? stack.segments : stack.segments
    goDir({ kind: 'file', root: stack.root, segments, path: e.path, name: e.name })
  }

  if (stack.kind === 'file') {
    return (
      <ArtifactViewer
        key={`${stack.root}:${stack.path}`}
        root={stack.root}
        path={stack.path}
        name={stack.name}
        onBack={() => history.back()}
      />
    )
  }

  const segments = stack.segments

  return (
    <div className="app-hub relative">
      <header className="app-page-head">
        <div className="app-page-head__side">
          {segments.length > 0 && (
            <BackButton
              label="返回"
              className="!min-h-0 !gap-0 !px-0.5 !py-0 [&_svg]:size-5"
              onClick={() => goto(segments.length - 1)}
            />
          )}
        </div>
        <h1 className="app-page-title">文件管理</h1>
        <div className="app-page-head__side app-page-head__side--right">
          <div className="header-actions-pill shrink-0">
            <div className="seg">
              {(['archive', 'staging'] as RootKey[]).map((k) => (
                <button
                  key={k}
                  type="button"
                  onClick={() => switchRoot(k)}
                  className={cn(
                    'seg__item seg__item--compact',
                    stack.root === k ? 'seg__item--active' : 'text-[var(--mute)]',
                  )}
                >
                  {k === 'archive' ? '归档' : '暂存'}
                </button>
              ))}
            </div>
          </div>
        </div>
      </header>

      <div className="shrink-0 px-4 pb-2">
        <div className="mt-2 flex min-w-0 items-center gap-1.5 whitespace-nowrap text-[12px] text-[var(--mute)]">
          <div className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto">
            <button
              type="button"
              className={cn('shrink-0', segments.length === 0 && 'text-[var(--ink)]')}
              onClick={() => goto(0)}
            >
              {stack.root === 'archive' ? '归档' : '暂存'}
            </button>
            {segments.map((seg, i) => (
              <span key={`${seg}-${i}`} className="flex shrink-0 items-center gap-0.5">
                <ChevronRight size={12} className="opacity-50" />
                <button
                  type="button"
                  onClick={() => goto(i + 1)}
                  className={i === segments.length - 1 ? 'text-[var(--ink)]' : undefined}
                >
                  {seg}
                </button>
              </span>
            ))}
          </div>
          <button
            type="button"
            aria-label="刷新"
            disabled={refreshing}
            onClick={() => void refreshNow()}
            className="flex h-6 shrink-0 items-center gap-1 rounded px-1 text-[12px] text-[var(--mute)] active:bg-[var(--ios-fill)] disabled:opacity-60"
          >
            <RefreshCw size={13} className={refreshing ? 'animate-spin' : undefined} />
            刷新
          </button>
        </div>
      </div>

      <div className="shrink-0 px-4 pb-2">
        <div className="flex items-center gap-1.5 rounded-[10px] bg-[var(--ios-fill)] px-2.5">
          <Search size={15} className="shrink-0 text-[var(--mute)]" />
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder="搜索当前目录…"
            className="min-w-0 flex-1 !bg-transparent py-2 text-[15px] text-[var(--ink)] outline-none"
          />
          {q && (
            <button type="button" aria-label="清空" onClick={() => setQ('')}>
              <X size={15} className="text-[var(--mute)]" />
            </button>
          )}
        </div>
      </div>

      <div className="app-hub__scroll">
        {loading ? (
          <div className="py-16 text-center text-[14px] text-[var(--mute)]">加载中…</div>
        ) : entries.filter((e) => !q.trim() || e.name.toLowerCase().includes(q.trim().toLowerCase()))
            .length === 0 ? (
          <EmptyState
            art="folder"
            title="这里是空的"
            hint="录制产出会按 平台/主播/日期 归档到这里"
          />
        ) : (
          <div className="card divide-y divide-[var(--hairline)]">
            {entries
              .filter((e) => !q.trim() || e.name.toLowerCase().includes(q.trim().toLowerCase()))
              .map((e) => (
              <div
                key={e.path}
                className="flex w-full items-center gap-1.5 pr-3 text-left transition-colors active:bg-[var(--ios-fill)]"
              >
                <button
                  type="button"
                  onClick={() => enter(e)}
                  className="flex min-w-0 flex-1 items-center gap-3 px-4 py-2.5 text-left"
                >
                  <span
                    className={cn(
                      'flex shrink-0 items-center justify-center overflow-hidden rounded-[6px]',
                      e.is_dir ? 'h-10 w-10' : 'h-10 bg-[#f0eefc] text-[#6b5bd2]',
                    )}
                    style={e.is_dir ? undefined : { width: thumbWidthFor(e.path) }}
                  >
                    {e.is_dir ? (
                      <img src={folderIcon.src} alt="" className="h-full w-full object-contain" />
                    ) : (
                      <FileThumb
                        key={artifactByEntry.get(e.path)?.id ?? 'none'}
                        artifactId={artifactByEntry.get(e.path)?.id}
                        onRatio={(ratio) =>
                          setThumbRatios((prev) =>
                            prev[e.path] === ratio ? prev : { ...prev, [e.path]: ratio },
                          )
                        }
                      />
                    )}
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[16px] tracking-[-0.01em] text-[var(--ink)]">{e.name}</span>
                    {!e.is_dir && (
                      <span className="block truncate text-[11px] text-[var(--mute)]">
                        {e.size !== null ? fmtSize(e.size) : ''}
                        {specs[e.path] ? ` · ${specs[e.path]}` : ''}
                      </span>
                    )}
                  </span>
                </button>
                {!e.is_dir && (
                  <>
                    <span aria-hidden="true" className="h-5 w-px shrink-0 bg-[var(--hairline)]" />
                    <button
                      type="button"
                      aria-label={`删除 ${e.name}`}
                      disabled={deletingFile}
                      onClick={() => setConfirmFile(e)}
                      className="shrink-0 rounded-full bg-red-50 px-2.5 py-1 text-[12px] font-medium text-red-500 transition-colors active:bg-red-100 disabled:opacity-50"
                    >
                      删除
                    </button>
                  </>
                )}
                {e.is_dir && (
                  <>
                    <span aria-hidden="true" className="h-5 w-px shrink-0 bg-[var(--hairline)]" />
                    <button
                      type="button"
                      aria-label={`删除 ${e.name}`}
                      disabled={deletingDir}
                      onClick={() => setConfirmDir(e)}
                      className="shrink-0 rounded-full bg-red-50 px-2.5 py-1 text-[12px] font-medium text-red-500 transition-colors active:bg-red-100 disabled:opacity-50"
                    >
                      删除
                    </button>
                  </>
                )}
                {e.is_dir && <ChevronRight size={16} className="shrink-0 text-[var(--mute)]" />}
              </div>
            ))}
          </div>
        )}
      </div>

      {stack.root === 'staging' && segments.length === 0 && (
        <button
          type="button"
          disabled={cleaning}
          aria-label="清理暂存（无引用残骸 + 空目录）"
          title="清理暂存（无引用残骸 + 空目录）"
          onClick={() => void cleanStaging()}
          className="app-fab"
        >
          {cleaning ? (
            <Loader2 size={24} className="animate-spin" />
          ) : (
            <FolderMinus size={24} strokeWidth={2.2} />
          )}
        </button>
      )}

      <AppCenterModal
        open={confirmDir !== null}
        title={confirmDir ? `删除文件夹「${confirmDir.name}」` : '删除文件夹'}
        onClose={() => {
          if (!deletingDir) setConfirmDir(null)
        }}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              disabled={deletingDir}
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)] disabled:opacity-50"
              onClick={() => setConfirmDir(null)}
            >
              取消
            </button>
            <button
              type="button"
              className="h-11 flex-1 rounded-[10px] bg-red-500 text-[16px] font-semibold text-white disabled:opacity-50"
              disabled={deletingDir}
              onClick={() => {
                const target = confirmDir
                if (target) void deleteDir(target)
              }}
            >
              {deletingDir ? '删除中…' : '删除'}
            </button>
          </div>
        }
      >
        <p className="text-center text-[15px] text-[var(--ink)]">
          确认删除
        </p>
      </AppCenterModal>

      <AppCenterModal
        open={confirmFile !== null}
        title={confirmFile ? `删除文件「${confirmFile.name}」` : '删除文件'}
        onClose={() => {
          if (!deletingFile) setConfirmFile(null)
        }}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              disabled={deletingFile}
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)] disabled:opacity-50"
              onClick={() => setConfirmFile(null)}
            >
              取消
            </button>
            <button
              type="button"
              className="h-11 flex-1 rounded-[10px] bg-red-500 text-[16px] font-semibold text-white disabled:opacity-50"
              disabled={deletingFile}
              onClick={() => {
                const target = confirmFile
                if (target) void deleteFile(target)
              }}
            >
              {deletingFile ? '删除中…' : '删除'}
            </button>
          </div>
        }
      >
        <p className="text-center text-[15px] text-[var(--ink)]">
          确认删除
        </p>
      </AppCenterModal>
    </div>
  )
}

/* ───────────────────────────────────────────────────────── 录像详情 ── */

function ArtifactViewer({
  root,
  path,
  name,
  onBack,
}: {
  root: RootKey
  path: string
  name: string
  onBack: () => void
}) {
  const { toast } = useOverlay()
  const refreshRooms = useAppStore((s) => s.refreshRooms)
  const [artifacts, setArtifacts] = useState<ArtifactRecord[]>([])
  const [loadingArtifacts, setLoadingArtifacts] = useState(true)
  const [probe, setProbe] = useState<FsProbeResult | null>(null)
  const [busy, setBusy] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState(false)
  const [playing, setPlaying] = useState(false)
  /** 缩略图真实比例（按路径记，避免换文件时短暂沿用旧比例）。 */
  const [thumbAspect, setThumbAspect] = useState<{ path: string; ratio: number } | null>(null)

  // 后端存相对路径（./media/archive/...），磁盘给绝对路径：按后缀兜底匹配
  const artifact = useMemo(() => {
    const rel = path.replace(/^\.?\//, '')
    return (
      artifacts.find((a) => a.path.replace(/^\.?\//, '') === rel) ??
      artifacts.find((a) => rel.endsWith(a.path.replace(/^\.\//, ''))) ??
      null
    )
  }, [artifacts, path])

  useEffect(() => {
    let alive = true
    void (async () => {
      try {
        // 按路径反查单条，不受列表条数上限影响（老录像也能正常播放/删除）。
        const out = await api.listArtifacts(undefined, 2000, path)
        if (alive) setArtifacts(out.artifacts)
      } catch {
        // 索引没加载到不影响后续错误提示
      } finally {
        if (alive) setLoadingArtifacts(false)
      }
      try {
        const sep = path.lastIndexOf('/')
        const dir = sep >= 0 ? path.slice(0, sep) : ''
        const p = await api.fsProbe(dir, path.slice(sep + 1))
        if (alive) setProbe(p)
      } catch {
        // 规格探测可失败（文件被移走 / ffprobe 不可用），不阻断页面
      }
    })()
    return () => {
      alive = false
    }
  }, [path, root])

  async function remove(): Promise<void> {
    setBusy(true)
    // 索引里没有这条录像（历史删除只删了记录、文件留盘）：按路径直接删文件，
    // 否则用户会碰到「成品不存在」但文件怎么都删不掉。
    const deleteByPath = async (): Promise<void> => {
      await api.fsDelete(path)
      toast('已删除文件', 'success')
      await refreshRooms()
      onBack()
    }
    try {
      if (!artifact) {
        await deleteByPath()
        return
      }
      try {
        await api.deleteArtifact(artifact.id)
      } catch (e) {
        const msg = (e as Error).message
        if (!msg.includes('成品不存在')) throw e
        await deleteByPath()
        return
      }
      setConfirmDelete(false)
      toast('已删除', 'success')
      await refreshRooms()
      onBack()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function postProcess(): Promise<void> {
    if (!artifact) {
      toast('未在索引里找到这条录像', 'warn')
      return
    }
    setBusy(true)
    try {
      await api.postArtifact(artifact.id)
      toast('已提交后处理', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  const streamUrl = artifact && !loadingArtifacts ? api.artifactStreamUrl(artifact.id) : null
  // 预览区比例：优先 ffprobe 宽高，其次缩略图加载得到的真实比例；未知时回落 16:9。
  const mediaRatio =
    probe?.video?.width && probe.video.height
      ? probe.video.width / probe.video.height
      : thumbAspect?.path === path
        ? thumbAspect.ratio
        : null
  // 竖屏按视口高度限宽，避免铺满整屏高度；横屏保持满宽。
  const mediaStyle = mediaRatio
    ? {
        aspectRatio: String(mediaRatio),
        maxWidth: mediaRatio < 1 ? `${Math.round(65 * mediaRatio)}vh` : undefined,
      }
    : undefined

  return (
    <AppPush
      title={name}
      onBack={onBack}
      scrollMode="top"
      right={
        artifact ? (
          <button
            type="button"
            className="header-icon-btn"
            aria-label="后处理"
            disabled={busy}
            onClick={() => void postProcess()}
          >
            <Wand2 size={18} />
          </button>
        ) : undefined
      }
    >
      <div className="flex flex-col gap-4 pb-10 pt-2">
        <div className="overflow-hidden rounded-[18px] bg-black shadow-[var(--shadow-card)]">
          {loadingArtifacts ? (
            <div className="flex aspect-video w-full items-center justify-center gap-2 text-[13px] text-white/70">
              <Loader2 size={16} className="animate-spin" />
              读取索引中…
            </div>
          ) : streamUrl ? (
            playing ? (
              <video
                src={streamUrl}
                poster={artifact ? api.artifactThumbUrl(artifact.id) : undefined}
                controls
                playsInline
                autoPlay
                style={mediaStyle}
                className={cn(
                  'mx-auto block max-h-[65vh] w-full bg-black object-contain',
                  !mediaStyle && 'aspect-video',
                )}
              />
            ) : (
              <button
                type="button"
                style={mediaStyle}
                className={cn(
                  'relative mx-auto flex w-full items-center justify-center overflow-hidden bg-black',
                  !mediaStyle && 'aspect-video',
                )}
                onClick={() => setPlaying(true)}
              >
                {artifact && (
                  <img
                    src={api.artifactThumbUrl(artifact.id)}
                    alt=""
                    className="absolute inset-0 h-full w-full object-cover opacity-80"
                    onLoad={(e) => {
                      const { naturalWidth, naturalHeight } = e.currentTarget
                      if (naturalWidth > 0 && naturalHeight > 0) {
                        setThumbAspect({ path, ratio: naturalWidth / naturalHeight })
                      }
                    }}
                  />
                )}
                <span className="absolute inset-0 bg-gradient-to-t from-black/70 via-black/10 to-transparent" />
                <span className="relative flex h-14 w-14 items-center justify-center rounded-full bg-white/20 text-white ring-1 ring-white/40 backdrop-blur-sm">
                  <Play size={24} fill="currentColor" className="translate-x-[1px]" />
                </span>
                <span className="absolute inset-x-0 bottom-3 text-center text-[12px] font-medium text-white/85">
                  点击播放
                </span>
              </button>
            )
          ) : (
            <div className="flex aspect-video w-full flex-col items-center justify-center gap-1 text-[13px] text-white/70">
              <span>这条录像不在索引里</span>
              <span className="text-white/40">可能已被移动或删除</span>
            </div>
          )}
        </div>

        <div>
          <div className="mb-1.5 px-1 text-[12px] font-medium text-[var(--mute)]">录像信息</div>
          <div className="ios-group">
            <Row label="文件" value={name} />
            {probe?.duration != null && (
              <>
                <Divider />
                <Row label="时长" value={fmtDuration(probe.duration)} />
              </>
            )}
            {probe?.video && (
              <>
                <Divider />
                <Row
                  label="规格"
                  value={[
                    probe.video.width && probe.video.height
                      ? `${probe.video.width}×${probe.video.height}`
                      : null,
                    probe.video.fps ? `${probe.video.fps.toFixed(0)}fps` : null,
                    probe.video.codec,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                />
              </>
            )}
            {artifact && (
              <>
                <Divider />
                <Row label="大小" value={fmtSize(artifact.size_bytes)} />
                <Divider />
                <Row
                  label="状态"
                  value={
                    <span
                      className={cn(
                        'inline-flex items-center gap-1.5',
                        artifact.verified
                          ? 'text-emerald-600'
                          : artifact.suspect
                            ? 'text-red-500'
                            : 'text-[var(--mute)]',
                      )}
                    >
                      <span className="h-1.5 w-1.5 rounded-full bg-current" />
                      {artifact.verified ? '已校验' : artifact.suspect ? '疑似损坏' : '未校验'}
                    </span>
                  }
                />
              </>
            )}
            <Divider />
            <Row label="路径" value={path} mono />
          </div>
        </div>

        <div className="ios-group">
          <button
            type="button"
            className="flex h-12 w-full items-center justify-center gap-1.5 text-[16px] font-medium text-red-500 active:bg-[var(--ios-fill)]"
            onClick={() => setConfirmDelete(true)}
          >
            <Trash2 size={16} />
            删除录像
          </button>
        </div>
      </div>

      <AppCenterModal
        open={confirmDelete}
        title="删除录像"
        onClose={() => {
          if (!busy) setConfirmDelete(false)
        }}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              disabled={busy}
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)] disabled:opacity-50"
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
              {busy ? '删除中…' : '删除'}
            </button>
          </div>
        }
      >
        <p className="text-center text-[15px] text-[var(--ink)]">
          确认删除
        </p>
      </AppCenterModal>
    </AppPush>
  )
}

function Row({ label, value, mono }: { label: string; value: ReactNode; mono?: boolean }) {
  return (
    <div className="flex items-center gap-3 px-4 py-3">
      <span className="w-[52px] shrink-0 text-[14px] text-[var(--mute)]">{label}</span>
      <span
        className={cn(
          'min-w-0 flex-1 break-all text-right text-[14px] text-[var(--ink)]',
          mono && 'font-mono text-[12px]',
        )}
      >
        {value}
      </span>
    </div>
  )
}

function Divider() {
  return <div className="ml-4 h-px bg-[var(--hairline)]" />
}

function FileThumb({
  artifactId,
  onRatio,
}: {
  artifactId?: string
  onRatio?: (ratio: number) => void
}) {
  const [attempt, setAttempt] = useState(0)
  const [failed, setFailed] = useState(false)
  const retryTimer = useRef<number | null>(null)

  useEffect(
    () => () => {
      if (retryTimer.current != null) window.clearTimeout(retryTimer.current)
    },
    [],
  )

  if (!artifactId || failed) return <FileVideo size={23} strokeWidth={1.9} />

  const base = api.artifactThumbUrl(artifactId)
  const src = attempt === 0 ? base : `${base}${base.includes('?') ? '&' : '?'}_r=${attempt}`
  return (
    <img
      // 缩略图首次由后端 ffmpeg 抽帧，列表一屏并发/短暂失败时不要永久留白：
      // 自动退避重试两次（带 _r 防止浏览器缓存失败响应），仍失败再回落图标。
      key={src}
      src={src}
      alt=""
      loading="lazy"
      className="h-full w-full object-cover"
      onLoad={(e) => {
        const { naturalWidth, naturalHeight } = e.currentTarget
        if (naturalWidth > 0 && naturalHeight > 0) onRatio?.(naturalWidth / naturalHeight)
      }}
      onError={() => {
        if (attempt >= 2) {
          setFailed(true)
          return
        }
        const next = attempt + 1
        retryTimer.current = window.setTimeout(
          () => setAttempt(next),
          next === 1 ? 250 : 800,
        )
      }}
    />
  )
}

/** 绝对路径 × 索引里的相对路径：按后缀兜底匹配（同 ArtifactViewer）。 */
function matchArtifact(artifacts: ArtifactRecord[], path: string): ArtifactRecord | null {
  const rel = path.replace(/^\.?\//, '')
  return (
    artifacts.find((a) => a.path.replace(/^\.?\//, '') === rel) ??
    artifacts.find((a) => rel.endsWith(a.path.replace(/^\.\//, ''))) ??
    null
  )
}

function fmtSize(bytes: number): string {
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(2)} GB`
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MB`
  return `${(bytes / 1024).toFixed(0)} KB`
}

function fmtDuration(sec: number): string {
  const s = Math.max(0, Math.round(sec))
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const r = s % 60
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${String(r).padStart(2, '0')}` : `${m}:${String(r).padStart(2, '0')}`
}
