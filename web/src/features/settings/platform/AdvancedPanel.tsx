'use client'

import { useAppStore } from '@/lib/stores/app'
import { ConfigFields, type ConfigField } from '../ConfigFields'

/** profile 叶子路径（去掉 `profiles.<id>.` 前缀）→ 中文标签。 */
const PROFILE_FIELD_LABELS: Record<string, string> = {
  kind: '站点类型',
  poll_base_sec: '轮询间隔（秒）',
  storage_root: '存储根目录',
  pipeline_ref: '后处理管道',
  'probe_budget.max_inflight': '探测并发上限',
  'probe_budget.min_interval_ms': '探测最小间隔（毫秒）',
  'retention.max_retain_days': '最长留存（天）',
  'retention.max_total_gb': '域总量上限（GB）',
  'retention.max_items': '单主播保留场次',
  'retention.delete_suspect_first': '优先清理可疑归档',
  'disk_watermark.warn_pct': '剩余告警阈值（%）',
  'disk_watermark.stop_pct': '停止录制阈值（%）',
  'disk_watermark.reserve_bytes': '硬预留缓冲（GB）',
  'nsfw_guard.blur_thumbnails': '缩略图打码',
  'nsfw_guard.skip_sensitive_frames': '跳过敏感帧采样',
  'nsfw_guard.require_confirm': '展示原图需二次确认',
  'nsfw_guard.blur_radius': '打码半径',
}

/** 把 `profiles.<id>` 下所有叶子摊平成配置字段（不猜 key，完全跟随后端结构）。 */
function flattenProfile(value: unknown, prefix: string, out: ConfigField[]): void {
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const entries = Object.entries(value as Record<string, unknown>)
    if (entries.length === 0) return
    for (const [k, v] of entries) flattenProfile(v, prefix ? `${prefix}.${k}` : k, out)
    return
  }
  if (value === null || value === undefined) return
  const leaf = prefix.split('.').slice(-1)[0]
  const suffix = prefix.split('.').slice(2).join('.')
  if (leaf === 'kind') {
    out.push({
      path: prefix,
      label: PROFILE_FIELD_LABELS.kind,
      kind: 'select',
      options: [
        { value: 'fsw', label: '常规域' },
        { value: 'nsfw', label: '成人域' },
      ],
    })
    return
  }
  out.push({
    path: prefix,
    label: PROFILE_FIELD_LABELS[suffix] ?? leaf,
    kind: typeof value === 'boolean' ? 'bool' : typeof value === 'number' ? 'number' : 'text',
    hint: PROFILE_FIELD_HINTS[suffix],
    zeroIsDefault: PROFILE_ZERO_IS_DEFAULT.has(suffix),
  })
}

/** 高级 profile 的分组（按 profile 内的二级前缀）。 */
const PROFILE_GROUPS: Array<{ prefix: string; title: string }> = [
  { prefix: '', title: '基础' },
  { prefix: 'probe_budget', title: '探测预算' },
  { prefix: 'retention', title: '留存与清理' },
  { prefix: 'disk_watermark', title: '磁盘水位' },
  { prefix: 'nsfw_guard', title: '打码与敏感帧' },
]

/** 只有真实「不限制」的字段才备注 0 的语义。 */
const PROFILE_FIELD_HINTS: Record<string, string> = {
  'retention.max_retain_days': '0 = 不限制',
  'retention.max_total_gb': '0 = 不限制',
  'retention.max_items': '0 = 不限制',
}

/** 0 = 用默认的字段：界面直接显示默认数值（不写 0）。 */
const PROFILE_ZERO_IS_DEFAULT = new Set([
  'poll_base_sec',
  'probe_budget.max_inflight',
  'probe_budget.min_interval_ms',
  'nsfw_guard.blur_radius',
])

/** 0 = 用默认 的字段对应的默认数值（poll_base_sec 另取 recorder.interval）。 */
const PROFILE_ZERO_DEFAULTS: Record<string, number> = {
  'probe_budget.max_inflight': 1,
  'probe_budget.min_interval_ms': 250,
  'nsfw_guard.blur_radius': 12,
}

const PROFILE_LABEL_ORDER = Object.keys(PROFILE_FIELD_LABELS)

export function AdvancedPanel({ platformId }: { platformId: string }) {
  const settings = useAppStore((s) => s.settings)
  const profiles = (settings.profiles ?? {}) as Record<string, unknown>
  const own = profiles[platformId]

  if (!own || typeof own !== 'object') {
    return (
      <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">
        该平台没有独立 profile，继承 default 域配置。
      </div>
    )
  }

  const fields: ConfigField[] = []
  flattenProfile(own, `profiles.${platformId}`, fields)

  const rel = (f: ConfigField): string => f.path.slice(`profiles.${platformId}.`.length)
  const recInterval = Number((settings.recorder as { interval?: number } | undefined)?.interval ?? 20)
  // 存储根默认为全局 output.staging 的上一级（与后端 `storage_root = <root>` 的展开一致）
  const output = (settings.output ?? {}) as { staging?: string }
  const staging = typeof output.staging === 'string' ? output.staging.trim().replace(/\/+$/, '') : ''
  const cut = staging.lastIndexOf('/')
  const effectiveStorageRoot = cut > 0 ? staging.slice(0, cut) : staging
  for (const f of fields) {
    if (rel(f) === 'disk_watermark.reserve_bytes') f.unitScale = 1024 ** 3
    if (PROFILE_ZERO_IS_DEFAULT.has(rel(f))) {
      const d = rel(f) === 'poll_base_sec' ? recInterval : PROFILE_ZERO_DEFAULTS[rel(f)]
      if (d !== undefined) f.defaultValue = String(d)
    }
    if (rel(f) === 'storage_root' && effectiveStorageRoot) f.defaultValue = effectiveStorageRoot
    if (rel(f) === 'pipeline_ref') f.defaultValue = '全局管道'
  }
  const rank = (f: ConfigField): number => {
    const i = PROFILE_LABEL_ORDER.indexOf(rel(f))
    return i < 0 ? 999 : i
  }
  const groups = PROFILE_GROUPS.map((g) => ({
    title: g.title,
    fields: fields
      .filter((f) => {
        const r = rel(f)
        if (g.prefix === '') return !r.includes('.')
        return r === g.prefix || r.startsWith(`${g.prefix}.`)
      })
      .sort((a, b) => rank(a) - rank(b)),
  })).filter((g) => g.fields.length > 0)

  return (
    <div className="flex flex-col gap-4">
      {groups.map((g) => (
        <ConfigFields key={g.title} title={g.title} fields={g.fields} hidePath />
      ))}
    </div>
  )
}
