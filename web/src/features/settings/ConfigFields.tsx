'use client'

import { useMemo, useState } from 'react'
import { useAppStore } from '@/lib/stores/app'
import { FolderPicker } from '@/components/ui/FolderPicker'
import { SelectField } from '@/components/ui/SelectField'
import { SwToggle } from '@/components/ui/SwToggle'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { cn } from '@/lib/utils'

type FieldKind = 'number' | 'text' | 'bool' | 'select'

export interface ConfigField {
  /** `recorder.interval` 这样的点路径 */
  path: string
  label: string
  kind: FieldKind
  min?: number
  placeholder?: string
  hint?: string
  /** kind === 'select' 时的候选（值 + 显示文案） */
  options?: Array<{ value: string; label: string }>
  /** 文本输入框加宽（长 URL 等） */
  wide?: boolean
  /** 数字字段的换算倍数：界面显示 = 原值 / unitScale，保存时乘回（如 字节 → GB 用 1024³） */
  unitScale?: number
  /** 0 = 用默认：界面显示默认数值（defaultValue）而不是 0；不改则仍存 0 */
  zeroIsDefault?: boolean
  /** 显示用的默认值：zeroIsDefault 时 0 显示它；文本为空时也显示它（只影响显示） */
  defaultValue?: string
}

/** 从 config 里按点路径取值；支持 `pipeline.stages[0].enabled` 的数组下标写法。 */
function readPath(config: Record<string, unknown>, path: string): unknown {
  let cur: unknown = config
  for (const seg of path.replace(/\[(\d+)\]/g, '.$1').split('.')) {
    if (typeof cur !== 'object' || cur === null) return undefined
    cur = (cur as Record<string, unknown>)[seg]
  }
  return cur
}

/** 下拉按钮按最长选项文案定宽：文案短不占宽，文案长给足。 */
function selectWidth(options: Array<{ label: string }>): number {
  let longest = 0
  for (const o of options) {
    let w = 0
    for (const ch of o.label) w += ch.charCodeAt(0) > 0xff ? 16 : 9
    longest = Math.max(longest, w)
  }
  return Math.min(260, Math.max(96, longest + 24 + 8 + 18 + 8))
}

/**
 * 配置字段组：每个字段失焦即保存（单字段写，走乐观锁）。
 *
 * 与旧 Vue 版的差异：旧版有「整批 saveAll」，这里沿用单字段语义（后端本来就是
 * 单字段 PUT），避免一次改十项时其中一项 409 导致整批失败。
 */
export function ConfigFields({
  title,
  fields,
  note,
}: {
  title?: string
  fields: ConfigField[]
  note?: string
  /** 不显示字段的点路径（已不再渲染路径，保留仅为兼容调用方） */
  hidePath?: boolean
}) {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [draft, setDraft] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  /** 正在挑目录的字段路径 */
  const [picking, setPicking] = useState<string | null>(null)

  const values = useMemo(() => {
    const out: Record<string, string> = {}
    for (const f of fields) {
      const v = readPath(settings, f.path)
      if (v === undefined || v === null) {
        out[f.path] = ''
      } else if (f.unitScale) {
        const n = Number(v) / f.unitScale
        out[f.path] = Number.isFinite(n) ? String(Math.round(n * 100) / 100) : String(v)
      } else if (f.zeroIsDefault && Number(v) === 0) {
        out[f.path] = f.defaultValue ?? ''
      } else if (f.defaultValue && String(v).trim() === '') {
        out[f.path] = f.defaultValue
      } else {
        out[f.path] = String(v)
      }
    }
    return out
  }, [fields, settings])

  async function save(path: string, raw: string, kind: FieldKind, scale?: number): Promise<void> {
    let value: unknown = raw
    if (kind === 'bool') {
      value = raw === 'true'
    } else if (kind === 'number') {
      const n = Number(raw)
      if (!Number.isFinite(n)) {
        toast('请输入数字', 'warn')
        return
      }
      value = scale ? n * scale : n
    }
    setBusy(true)
    try {
      await updateField(path, value)
      setDraft((d) => {
        const next = { ...d }
        delete next[path]
        return next
      })
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  return (
    <div>
      {title ? <div className="ios-group-title">{title}</div> : null}
      <div className="ios-group">
        {fields.map((f, i) => (
          <div key={f.path}>
            {i > 0 && <div className="ml-4 h-px bg-[var(--hairline)]" />}
            <div className="flex min-h-[48px] items-center gap-3 px-4 py-1.5">
              <span className="min-w-0 flex-1">
                <span className="flex flex-wrap items-baseline gap-x-1.5">
                  <span className="text-[15px] text-[var(--ink)]">{f.label}</span>
                  {f.hint && <span className="text-[11px] text-[var(--mute)]">{f.hint}</span>}
                </span>
              </span>
              {f.kind === 'select' ? (
                <SelectField
                  value={values[f.path] ?? ''}
                  options={f.options ?? []}
                  disabled={busy}
                  onChange={(v) => void save(f.path, v, 'text')}
                  style={{ width: selectWidth(f.options ?? []) }}
                />
              ) : f.kind === 'bool' ? (
                <SwToggle
                  checked={values[f.path] === 'true'}
                  ariaLabel={f.label}
                  disabled={busy}
                  onChange={() => void save(f.path, values[f.path] === 'true' ? 'false' : 'true', 'bool')}
                />
              ) : f.kind === 'text' && /\.(root|dir|path)$/.test(f.path) ? (
                <div className="flex min-w-0 items-center gap-1">
                  <input
                    type="text"
                    disabled={busy}
                    value={draft[f.path] ?? values[f.path] ?? ''}
                    onChange={(e) => setDraft((d) => ({ ...d, [f.path]: e.target.value }))}
                    onBlur={(e) => {
                      const cur = draft[f.path]
                      if (cur === undefined || cur === values[f.path]) return
                      void save(f.path, e.target.value, 'text')
                    }}
                    className="cfgtext min-w-0 flex-1"
                  />
                  <button
                    type="button"
                    aria-label="选择目录"
                    onClick={() => setPicking(f.path)}
                    className="shrink-0 rounded-lg px-2 py-1 text-[12px] font-medium text-[var(--brand)] active:bg-[var(--ios-fill)]"
                  >
                    选择
                  </button>
                </div>
              ) : (
              <span className="flex shrink-0 items-center gap-1.5">
                <input
                  type={f.kind === 'number' ? 'number' : 'text'}
                  inputMode={f.kind === 'number' ? 'numeric' : undefined}
                  min={f.min}
                  disabled={busy}
                  placeholder={f.placeholder}
                  className={cn(
                    f.kind === 'number' ? 'cfgnum' : f.wide ? 'cfgtext !w-[220px]' : 'cfgtext !w-[150px]',
                  )}
                  value={draft[f.path] ?? values[f.path] ?? ''}
                  onChange={(e) => setDraft((d) => ({ ...d, [f.path]: e.target.value }))}
                  onBlur={(e) => {
                    const cur = draft[f.path]
                    if (cur === undefined) return
                    if (cur === values[f.path]) return
                    void save(f.path, e.target.value, f.kind, f.unitScale)
                  }}
                />
              </span>
              )}
            </div>
          </div>
        ))}
      </div>
      {note ? <p className="mt-2 px-1 text-[12px] leading-relaxed text-[var(--mute)]">{note}</p> : null}

      <FolderPicker
        open={picking !== null}
        initial={picking ? (draft[picking] ?? values[picking]) : ''}
        onClose={() => setPicking(null)}
        onPick={(p) => {
          if (picking) void save(picking, p, 'text')
        }}
      />
    </div>
  )
}
