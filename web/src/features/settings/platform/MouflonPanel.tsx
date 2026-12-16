'use client'

import { useCallback, useEffect, useState } from 'react'
import { CheckCircle2, Plus, Trash2 } from 'lucide-react'
import { api } from '@/lib/api/client'
import type { MouflonKey, MouflonView } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { cn } from '@/lib/utils'
import { ConfigFields } from '../ConfigFields'

/* ─────────────────────────────────────────────── MOLFON 密钥 ── */

export function MouflonPanel({ platformId }: { platformId?: string }) {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [keys, setKeys] = useState<MouflonKey[]>([])
  const [view, setView] = useState<MouflonView | null>(null)
  const [newPkey, setNewPkey] = useState('')
  const [newPdkey, setNewPdkey] = useState('')
  const [busy, setBusy] = useState(false)

  const cfg = platformId
    ? (((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[platformId] ?? {})
    : {}
  const extra = (cfg.extra ?? {}) as Record<string, unknown>
  const selected = platformId
    ? String(extra.mouflon_keys ?? '')
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    : []

  const load = useCallback(async (): Promise<void> => {
    try {
      const [list, info] = await Promise.all([api.mouflonKeys(), api.mouflon()])
      setKeys(list)
      setView(info)
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }, [toast])

  useEffect(() => {
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    void load()
  }, [load])

  async function toggle(pkey: string): Promise<void> {
    if (!platformId) return
    const next = selected.includes(pkey)
      ? selected.filter((k) => k !== pkey)
      : [...selected, pkey]
    try {
      await updateField(`platforms_cfg.${platformId}.extra.mouflon_keys`, next.join(','))
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function add(): Promise<void> {
    const pkey = newPkey.trim()
    if (!pkey) return
    setBusy(true)
    try {
      await api.mouflonAddKey(pkey, newPdkey.trim() || undefined)
      setNewPkey('')
      setNewPdkey('')
      await load()
      toast('已添加', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function remove(pkey: string): Promise<void> {
    setBusy(true)
    try {
      await api.mouflonRemoveKey(pkey)
      await load()
      toast('已移除', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function sync(): Promise<void> {
    setBusy(true)
    try {
      const r = await api.mouflonSync()
      toast(`已同步 ${r.added ?? 0} 条`, 'success')
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-3">
      <ConfigFields
        title="Worker 配置"
        fields={[
          {
            path: 'mouflon.worker_url',
            label: 'Worker 地址',
            kind: 'text',
            placeholder: 'https://your-worker.example.com/keys（留空只用内置表）',
            wide: true,
          },
          { path: 'mouflon.sync_interval', label: '同步间隔（秒）', kind: 'number', min: 0 },
          {
            path: 'mouflon.auth_token',
            label: '鉴权令牌（Auth Token）',
            kind: 'text',
            placeholder: view?.has_auth_token ? '已设置（不回显，留空不改）' : '未设置',
          },
        ]}
        hidePath
      />
      <div className="ios-group-title">密钥表（全局共享）</div>
      {view && (
        <div className="card flex flex-wrap gap-x-4 gap-y-1 px-4 py-2.5 text-[11px] text-[var(--mute)]">
          <span>共 <b className="text-[var(--ink)]">{view.keys}</b> 条</span>
          <span>内置 <b className="text-[var(--ink)]">{view.builtin}</b></span>
          <span>含 keystream <b className="text-[var(--ink)]">{view.with_keystream}</b></span>
          <span>同步间隔 <b className="text-[var(--ink)]">{view.sync_interval}s</b></span>
          <span>{view.has_auth_token ? '已授权' : '未授权'}</span>
        </div>
      )}
      <div className="ios-group">
        {keys.length === 0 ? (
          <div className="px-4 py-6 text-center text-[14px] text-[var(--mute)]">密钥表为空</div>
        ) : (
          keys.map((k, i) => {
            const on = selected.includes(k.pkey)
            return (
              <div
                key={k.pkey}
                className={cn('flex items-center gap-2 px-4 py-2.5', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}
              >
                {platformId ? (
                  <button
                    type="button"
                    onClick={() => void toggle(k.pkey)}
                    className="flex min-w-0 flex-1 items-center gap-2 text-left"
                  >
                    <span
                      className={cn(
                        'flex h-5 w-5 shrink-0 items-center justify-center rounded-full border',
                        on ? 'border-[var(--brand)] bg-[var(--brand)] text-white' : 'border-slate-300 bg-white',
                      )}
                    >
                      {on && <CheckCircle2 size={12} />}
                    </span>
                    <span className="min-w-0 flex-1 truncate font-mono text-[13px] text-[var(--ink)]">
                      {k.pkey}
                    </span>
                  </button>
                ) : (
                  <span className="min-w-0 flex-1 truncate font-mono text-[13px] text-[var(--ink)]">
                    {k.pkey}
                  </span>
                )}
                <button
                  type="button"
                  aria-label="移除"
                  disabled={busy}
                  onClick={() => void remove(k.pkey)}
                  className="header-icon-btn text-slate-400"
                >
                  <Trash2 size={16} />
                </button>
              </div>
            )
          })
        )}
      </div>

      <div className="flex gap-2">
        <input
          value={newPkey}
          onChange={(e) => setNewPkey(e.target.value)}
          placeholder="pkey"
          className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
        />
        <input
          value={newPdkey}
          onChange={(e) => setNewPdkey(e.target.value)}
          placeholder="pdkey（可选）"
          className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
        />
        <button
          type="button"
          disabled={busy}
          onClick={() => void add()}
          className="shrink-0 rounded-[10px] bg-[var(--brand)] px-3 text-white disabled:opacity-50"
          aria-label="添加密钥"
        >
          <Plus size={18} />
        </button>
      </div>

      <button
        type="button"
        disabled={busy}
        onClick={() => void sync()}
        className="h-11 w-full rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[var(--brand)] disabled:opacity-50"
      >
        从云端同步密钥表
      </button>

    </div>
  )
}
