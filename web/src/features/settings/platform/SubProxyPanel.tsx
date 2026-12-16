'use client'

import { useEffect, useState } from 'react'
import { api } from '@/lib/api/client'
import { useAppStore } from '@/lib/stores/app'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { SelectField } from '@/components/ui/SelectField'

/* ─────────────────────────────────────────────── 子平台代理 ── */

export function SubProxyPanel({ platformId }: { platformId: string }) {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [plats, setPlats] = useState<Array<{ id: number; name: string; channel: string }>>([])

  const cfg = ((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[platformId] ?? {}
  const subProxies = (cfg.sub_proxies ?? {}) as Record<string, boolean>

  useEffect(() => {
    void (async () => {
      try {
        const r = await api.getAddOptions(platformId, `${platformId}_sub_platforms`)
        setPlats(
          r.options
            .map((o) => ({ id: Number(o.value), name: o.label, channel: '' }))
            .filter((p) => Number.isFinite(p.id)),
        )
      } catch (e) {
        toast((e as Error).message, 'error')
      }
    })()
  }, [platformId, toast])

  function mode(id: number): string {
    const m = subProxies[String(id)]
    return m === true ? 'on' : m === false ? 'off' : 'default'
  }

  async function setMode(id: number, v: string): Promise<void> {
    const next = { ...subProxies }
    if (v === 'default') delete next[String(id)]
    else next[String(id)] = v === 'on'
    try {
      await updateField(`platforms_cfg.${platformId}.sub_proxies`, next)
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  return (
    <div className="flex flex-col gap-3">
      <div className="ios-group-title">子平台代理</div>
      {plats.length === 0 ? (
        <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">读取子平台…</div>
      ) : (
        <div className="ios-group">
          {plats.map((p, i) => (
            <div key={p.id}>
              {i > 0 && <div className="ml-4 h-px bg-[var(--hairline)]" />}
              <div className="flex min-h-[48px] items-center gap-3 px-4 py-1.5">
                <span className="min-w-0 flex-1 truncate text-[15px] text-[var(--ink)]">
                  {p.name || p.channel || p.id}
                </span>
                <div className="w-[130px] shrink-0">
                  <SelectField
                    value={mode(p.id)}
                    options={[
                      { value: 'default', label: '跟随默认' },
                      { value: 'on', label: '走代理' },
                      { value: 'off', label: '直连' },
                    ]}
                    title="代理方式"
                    onChange={(v) => void setMode(p.id, v)}
                  />
                </div>
              </div>
            </div>
          ))}
        </div>
      )}
      <p className="px-1 text-[12px] leading-relaxed text-[var(--mute)]">
        显式项优先；未配置时跟随平台的「走代理」开关。
      </p>
    </div>
  )
}
