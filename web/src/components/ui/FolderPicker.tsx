'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { ChevronLeft, Folder } from 'lucide-react'
import { api } from '@/lib/api/client'
import type { DirEntry } from '@/lib/api/types'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { useOverlay } from '@/components/overlay/OverlayContext'

/**
 * 目录选择器：给「存储根目录」这类字段挑真实目录。
 *
 * 数据源 `/api/fs/list`（后端 fsguard 白名单内的根与子目录），支持上一级、
 * 点文件夹逐层进入。空路径 = 默认根。
 */
export function FolderPicker({
  open,
  initial,
  onClose,
  onPick,
}: {
  open: boolean
  initial?: string
  onClose: () => void
  onPick: (path: string) => void
}) {
  const { toast } = useOverlay()
  const [path, setPath] = useState('')
  const [parent, setParent] = useState<string | null>(null)
  const [entries, setEntries] = useState<DirEntry[]>([])
  const [loading, setLoading] = useState(false)
  const seq = useRef(0)

  const load = useCallback(
    async (target: string): Promise<void> => {
      const my = ++seq.current
      setLoading(true)
      try {
        const out = await api.fsList(target)
        if (my !== seq.current) return
        setPath(out.path)
        setParent(out.parent)
        setEntries(
          out.entries
            .filter((e) => e.is_dir && !e.name.startsWith('.'))
            .sort((a, b) => a.name.localeCompare(b.name)),
        )
      } catch (e) {
        if (my === seq.current) toast((e as Error).message, 'error')
      } finally {
        if (my === seq.current) setLoading(false)
      }
    },
    [toast],
  )

  useEffect(() => {
    if (!open) return
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    void load(initial && initial.trim() ? initial.trim() : '')
    return () => {
      seq.current += 1
    }
  }, [initial, load, open])

  return (
    <AppCenterModal
      open={open}
      title="选择目录"
      onClose={onClose}
      cardClassName="max-h-[80vh]"
      footer={
        <div className="flex items-center gap-2">
          <span className="mr-auto min-w-0 flex-1 truncate font-mono text-[11px] text-[var(--mute)]">
            {path || '默认根'}
          </span>
          <button
            type="button"
            className="h-10 rounded-[10px] bg-[var(--ios-fill)] px-4 text-[15px] font-medium text-[var(--ink)]"
            onClick={onClose}
          >
            取消
          </button>
          <button
            type="button"
            disabled={!path}
            className="h-10 rounded-[10px] bg-[var(--brand)] px-4 text-[15px] font-semibold text-white disabled:opacity-50"
            onClick={() => {
              if (path) onPick(path)
              onClose()
            }}
          >
            选这个
          </button>
        </div>
      }
    >
      <div className="flex max-h-[60vh] flex-col">
        <div className="flex shrink-0 items-center gap-2 border-b border-[var(--hairline)] pb-2">
          <button
            type="button"
            disabled={!parent || loading}
            onClick={() => parent && void load(parent)}
            className="flex items-center gap-0.5 rounded-lg px-1 py-1 text-[14px] text-[var(--brand)] disabled:opacity-40"
          >
            <ChevronLeft size={16} />
            上一级
          </button>
          <span className="ml-auto truncate text-[12px] text-[var(--mute)]">
            {loading ? '读取中…' : `${entries.length} 个文件夹`}
          </span>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto">
          {entries.length === 0 && !loading ? (
            <div className="py-10 text-center text-[14px] text-[var(--mute)]">没有子文件夹</div>
          ) : (
            entries.map((e) => (
              <button
                key={e.path}
                type="button"
                disabled={loading}
                onClick={() => void load(e.path)}
                className="flex w-full items-center gap-2.5 border-b border-[var(--hairline)] px-1 py-2.5 text-left last:border-b-0 disabled:opacity-50"
              >
                <Folder size={16} className="shrink-0 text-[var(--brand)]" />
                <span className="min-w-0 flex-1 truncate text-[15px] text-[var(--ink)]">{e.name}</span>
              </button>
            ))
          )}
        </div>
      </div>
    </AppCenterModal>
  )
}
