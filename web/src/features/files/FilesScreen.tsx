'use client'

import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react'
import { ChevronRight, FileVideo, Folder, FolderMinus, Loader2, Play, Search, Trash2, Wand2, X } from 'lucide-react'
import { api } from '@/lib/api/client'
import type { ArtifactRecord, DirEntry, FsProbeResult } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { AppPush } from '@/components/ui/AppPush'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { BackButton } from '@/components/ui/BackButton'
import { EmptyState } from '@/components/ui/EmptyState'
import { useOverlay } from '@/components/overlay/OverlayContext'
import type { TabRoute } from '@/shell'
import { makeHref } from '@/shell/nav/urlNav'
import { usePageHistory, useTabLocation, useTabUrlSync } from '@/shell/nav/useTabHistory'
import { cn } from '@/lib/utils'

const FILES_TAB: TabRoute = '/files'
const FILES_ROOT_HREF = makeHref(FILES_TAB)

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
  const [stack, setStack] = useState<Stack>({ kind: 'dir', root: 'archive', segments: [] })
  const [entries, setEntries] = useState<DirEntry[]>([])
  const [currentPath, setCurrentPath] = useState('')
  const [loading, setLoading] = useState(false)
  const [q, setQ] = useState('')
  /** 逐文件规格缓存：rel → 文本 / 'loading' / 'error' */
  const [specs, setSpecs] = useState<Record<string, string>>({})
  /** 成品索引：按绝对路径匹配，给文件行取缩略图 id。 */
  const [artifacts, setArtifacts] = useState<ArtifactRecord[]>([])
  const [deletingDir, setDeletingDir] = useState(false)
  const [confirmDir, setConfirmDir] = useState<DirEntry | null>(null)
  const [cleaning, setCleaning] = useState(false)
  const { toast } = useOverlay()

  const basePath = useMemo(() => {
    const hit = roots.find((r) => r.replace(/\/+$/, '').endsWith(`/${stack.root}`))
    return hit ?? roots[0] ?? ''
  }, [roots, stack.root])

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
  })
  const history = usePageHistory(FILES_TAB, FILES_ROOT_HREF, () =>
    setStack({ kind: 'dir', root: 'archive', segments: [] }),
  )

  const loadDir = useCallback(
    async (path: string, key: RootKey, segments: string[]) => {
      setLoading(true)
      try {
        const out = await api.fsList(path)
        setCurrentPath(out.path)
        if (out.roots?.length) setRoots(out.roots)
        setEntries(
          out.entries
            .filter((e) => !e.name.startsWith('.'))
            .sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name)),
        )
        if (!path) setStack({ kind: 'dir', root: key, segments })
      } catch (e) {
        toast((e as Error).message, 'error')
      } finally {
        setLoading(false)
      }
    },
    [toast],
  )

  // 首次：空路径拿默认根（archive）
  useEffect(() => {
    void (async () => {
      try {
        const out = await api.fsList('')
        setRoots(out.roots ?? [])
        setCurrentPath(out.path)
        setEntries(
          out.entries
            .filter((e) => !e.name.startsWith('.'))
            .sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name)),
        )
      } catch (e) {
        toast((e as Error).message, 'error')
      }
    })()
  }, [toast])

  // 成品索引：文件行靠它匹配 artifact id 取首帧缩略图。
  useEffect(() => {
    void api
      .listArtifacts(undefined, 2000)
      .then((out) => setArtifacts(out.artifacts))
      .catch(() => undefined)
  }, [])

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

  // 逐文件规格探测（只探当前目录前 12 个，串行避免打爆 ffprobe）
  useEffect(() => {
    if (!currentPath) return
    const files = entries.filter((e) => !e.is_dir && specs[e.path] === undefined).slice(0, 12)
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

  function goDir(next: Stack): void {
    setStack(next)
    history.push(stackHref(next))
  }

  /** 跳到当前根下的第 index 层（0 = 根）。 */
  function goto(index: number): void {
    const nextSegments = stack.segments.slice(0, index)
    goDir({ kind: 'dir', root: stack.root, segments: nextSegments })
    void loadDir(
      [basePath.replace(/\/+$/, ''), ...nextSegments].filter(Boolean).join('/'),
      stack.root,
      nextSegments,
    )
  }

  /** 手动清理 staging：无引用残骸 + 空目录。 */
  async function cleanStaging(): Promise<void> {
    setCleaning(true)
    try {
      const r = await api.fsCleanup(basePath)
      toast(
        `已清理 ${r.files} 个文件（${(r.bytes / 1024 ** 2).toFixed(0)} MB）、${r.empty_dirs} 个空目录`,
        'success',
      )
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
      if (e.name.startsWith('.')) continue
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
      const hit: ArtifactRecord[] = []
      for (const e of all) {
        if (e.is_dir) continue
        const rel = e.path.replace(/^\/+/, '')
        const found =
          byPath.get(rel) ??
          [...byPath.entries()].find(([k]) => rel === k || rel.endsWith(`/${k}`))?.[1]
        if (found) hit.push(found)
      }
      if (hit.length === 0) {
        const p = await purgeShell(dirAbs)
        if (p && p.kept_files > 0) toast(`目录里还有 ${p.kept_files} 个非索引文件，未删除`, 'warn')
        else toast('文件夹已清理', 'success')
      } else {
        for (const a of hit) await api.deleteArtifact(a.id)
        const p = await purgeShell(dirAbs)
        if (p && p.kept_files > 0) {
          toast(`已删除 ${hit.length} 个成品；还有 ${p.kept_files} 个非索引文件，文件夹保留`, 'warn')
        } else {
          toast(`已删除 ${hit.length} 个文件，文件夹已清理`, 'success')
        }
      }
      await loadDir(currentPath, stack.root, stack.kind === 'dir' ? stack.segments : [])
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setDeletingDir(false)
    }
  }

  function switchRoot(key: RootKey): void {
    const base = roots.find((r) => r.replace(/\/+$/, '').endsWith(`/${key}`))
    if (!base) {
      toast(`未配置${key === 'archive' ? '归档' : '暂存'}目录`, 'warn')
      return
    }
    goDir({ kind: 'dir', root: key, segments: [] })
    void loadDir(base, key, [])
  }

  function enter(e: DirEntry): void {
    if (e.is_dir) {
      const next: Stack = {
        kind: 'dir',
        root: stack.root,
        segments: [...(stack.kind === 'dir' ? stack.segments : []), e.name],
      }
      goDir(next)
      void loadDir(e.path, next.root, next.kind === 'dir' ? next.segments : [])
      return
    }
    const segments = stack.kind === 'dir' ? stack.segments : stack.segments
    goDir({ kind: 'file', root: stack.root, segments, path: e.path, name: e.name })
  }

  if (stack.kind === 'file') {
    return (
      <ArtifactViewer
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
      <header
        className="grid shrink-0 grid-cols-[1fr_auto_1fr] items-center gap-2 px-4 pb-2"
        style={{ paddingTop: 'calc(var(--nav-safe-top) + 8px)' }}
      >
        {segments.length > 0 ? (
          <BackButton
            label="返回"
            className="!min-h-0 !gap-0 !px-0.5 !py-0 justify-self-start [&_svg]:size-5"
            onClick={() => goto(segments.length - 1)}
          />
        ) : (
          <span />
        )}
        <h1 className="truncate text-center text-[20px] font-normal tracking-[-0.01em] text-[var(--ink)]">
          文件管理
        </h1>
        <div className="header-actions-pill justify-self-end">
          <div className="inline-flex rounded-[9px] bg-[var(--ios-fill)] p-0.5">
            {(['archive', 'staging'] as RootKey[]).map((k) => (
              <button
                key={k}
                type="button"
                onClick={() => switchRoot(k)}
                className={cn(
                  'rounded-[7px] px-3 py-1 text-[13px] font-medium transition-colors',
                  stack.root === k ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
                )}
              >
                {k === 'archive' ? '归档' : '暂存'}
              </button>
            ))}
          </div>
        </div>
      </header>

      <div className="shrink-0 px-4 pb-2">
        <div className="mt-2 flex min-w-0 items-center gap-0.5 overflow-x-auto whitespace-nowrap text-[12px] text-[var(--mute)]">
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
                  className="flex min-w-0 flex-1 items-center gap-3 px-4 py-3.5 text-left"
                >
                  <span
                    className={cn(
                      'flex shrink-0 items-center justify-center overflow-hidden rounded-[12px]',
                      e.is_dir
                        ? 'h-11 w-11 bg-[#fff4d6] text-[#e69b00]'
                        : 'h-11 w-16 bg-[#f0eefc] text-[#6b5bd2]',
                    )}
                  >
                    {e.is_dir ? (
                      <Folder size={24} strokeWidth={1.8} fill="currentColor" fillOpacity={0.25} />
                    ) : (
                      <FileThumb artifactId={artifactByEntry.get(e.path)?.id} />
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
          className="absolute bottom-5 right-4 z-30 flex h-[56px] w-[56px] items-center justify-center rounded-full bg-[#007aff] text-white shadow-[0_12px_26px_-8px_rgba(0,122,255,0.65)] transition-transform active:scale-95 disabled:opacity-50"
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
        onClose={() => setConfirmDir(null)}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)]"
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
                setConfirmDir(null)
                if (target) void deleteDir(target)
              }}
            >
              删除
            </button>
          </div>
        }
      >
        <p className="text-[15px] text-[var(--ink)]">
          将删除「{confirmDir?.name}」下的全部成品文件。索引外的文件会保留、文件夹也会保留。不可恢复。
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
  const [probe, setProbe] = useState<FsProbeResult | null>(null)
  const [busy, setBusy] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState(false)
  const [playing, setPlaying] = useState(false)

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
    void (async () => {
      try {
        const out = await api.listArtifacts(undefined, 500)
        setArtifacts(out.artifacts)
      } catch {
        // 索引没加载到不影响播放（stream 只认 id）
      }
      try {
        const sep = path.lastIndexOf('/')
        const dir = sep >= 0 ? path.slice(0, sep) : ''
        setProbe(await api.fsProbe(dir, path.slice(sep + 1)))
      } catch {
        // 规格探测可失败（文件被移走 / ffprobe 不可用），不阻断页面
      }
    })()
  }, [path, root])

  async function remove(): Promise<void> {
    if (!artifact) {
      toast('未在索引里找到这条录像', 'warn')
      return
    }
    setBusy(true)
    try {
      await api.deleteArtifact(artifact.id)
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

  const streamUrl = artifact ? api.artifactStreamUrl(artifact.id) : null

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
      <div className="flex flex-col gap-4 px-4 pb-10 pt-2">
        <div className="overflow-hidden rounded-[18px] bg-black shadow-[var(--shadow-card)]">
          {streamUrl ? (
            playing ? (
              <video
                src={streamUrl}
                poster={artifact ? api.artifactThumbUrl(artifact.id) : undefined}
                controls
                playsInline
                autoPlay
                className="aspect-video w-full"
              />
            ) : (
              <button
                type="button"
                className="relative flex aspect-video w-full items-center justify-center overflow-hidden bg-black"
                onClick={() => setPlaying(true)}
              >
                {artifact && (
                  <img
                    src={api.artifactThumbUrl(artifact.id)}
                    alt=""
                    className="absolute inset-0 h-full w-full object-cover opacity-80"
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

        {artifact && (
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
        )}
      </div>

      <AppCenterModal
        open={confirmDelete}
        title="删除录像"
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
          删除后文件不可恢复（索引记录一并移除）。确定删除？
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

function FileThumb({ artifactId }: { artifactId?: string }) {
  const [failed, setFailed] = useState(false)
  if (!artifactId || failed) return <FileVideo size={23} strokeWidth={1.9} />
  return (
    <img
      src={api.artifactThumbUrl(artifactId)}
      alt=""
      loading="lazy"
      className="h-full w-full object-cover"
      onError={() => setFailed(true)}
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
