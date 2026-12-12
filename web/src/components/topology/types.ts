// 取流拓扑的共享类型与配色（父图、节点卡、详情弹层共用，避免三份拷贝）。
import type { Platform } from '../../api/types'

export interface CrackStep {
  t: string
  d?: string
}
export interface BaoyuChild {
  code: string
  name: string
  route: string
  steps: CrackStep[]
}
export interface DecryptGroup {
  key: string
  title: string
  dot: string
  items: Platform[]
}

/** 链路节点：中间一列是主链，`left` / `right` 是挂在两侧的旁路信息。 */
export interface GraphNode {
  id: string
  l?: string
  name: string
  desc?: string
  metric?: string
  unit?: string
  tint?: string
  rows?: Array<{ k: string; v: string }>
  /** 弹层里的完整参数。 */
  details?: Array<{ k: string; v: string }>
  bar?: number | null
  dashed?: boolean
  kind?: 'stage' | 'origin' | 'decrypt' | 'agora'
  left?: { title: string; items: string[] }
  right?: { title: string; items: string[] }
}

/** 层徽标底色。 */
export const TINTS: Record<string, string> = {
  slate: 'bg-slate-500 text-white',
  indigo: 'bg-indigo-500 text-white',
  sky: 'bg-sky-500 text-white',
  emerald: 'bg-emerald-500 text-white',
  teal: 'bg-teal-500 text-white',
  amber: 'bg-amber-500 text-white',
  rose: 'bg-rose-500 text-white',
  fuchsia: 'bg-fuchsia-600 text-white',
  violet: 'bg-violet-500 text-white',
}

/** 卡片头部渐变起点。 */
export const HEADS: Record<string, string> = {
  slate: 'from-slate-50',
  indigo: 'from-indigo-50/70',
  sky: 'from-sky-50/70',
  emerald: 'from-emerald-50/70',
  teal: 'from-teal-50/70',
  amber: 'from-amber-50/70',
  rose: 'from-rose-50/70',
  fuchsia: 'from-fuchsia-50/60',
  violet: 'from-violet-50/70',
}

/** 磁盘水位条配色：≥90% 红、≥75% 黄、其余绿。 */
export function barTone(p?: number | null): string {
  if (p == null) return 'bg-slate-300'
  if (p >= 90) return 'bg-rose-500'
  if (p >= 75) return 'bg-amber-500'
  return 'bg-emerald-500'
}

/** 平台「拿到明文流」的形态徽标。 */
export function formBadge(p: Platform): { text: string; cls: string } {
  if (p.needs_crypto_module) return { text: '专用解密', cls: 'bg-amber-50 text-amber-600' }
  if (p.needs_webrtc) return { text: 'RTP', cls: 'bg-violet-50 text-violet-600' }
  if (p.is_hls) return { text: '分片', cls: 'bg-cyan-50 text-cyan-600' }
  return { text: '直链', cls: 'bg-slate-50 text-slate-500' }
}
