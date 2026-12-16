/**
 * 平台展示元数据（唯一模块）：分类、排序权重、logo、状态文案与错误前缀。
 *
 * 这些是**纯展示**信息，不参与业务逻辑；后端能力矩阵仍是唯一能力真相。
 * 业务层（添加/监控/配置）不得再新增平台名分支，需要平台专属展示差异时统一加在这里。
 */
import type { StaticImageData } from 'next/image'
import type { PlatformField } from '@/lib/api/types'
import amateurtv from '@/assets/amateurtv.png'
import baoyu from '@/assets/baoyu.png'
import bigo from '@/assets/bigo.png'
import cam4 from '@/assets/cam4.png'
import camsoda from '@/assets/camsoda.png'
import chaturbate from '@/assets/chaturbate.png'
import douyin from '@/assets/douyin.png'
import duocai from '@/assets/duocai.png'
import fc2 from '@/assets/fc2.png'
import pandatv from '@/assets/pandatv.png'
import soop from '@/assets/soop.png'
import stripchat from '@/assets/stripchat.svg'

/* ───────────────────────────────────────────────── 平台分类 ── */

export type PlatformCategoryKey = 'domestic' | 'overseas' | 'private' | 'direct'

export const PLATFORM_CATEGORY_ORDER: PlatformCategoryKey[] = [
  'domestic',
  'overseas',
  'private',
  'direct',
]

/** 添加栏里的短标签（系统设置页的分组标题仍用「国内平台」这类长名）。 */
export const PLATFORM_CATEGORY_LABELS: Record<PlatformCategoryKey, string> = {
  domestic: '国内',
  overseas: '海外',
  private: '私密',
  direct: '直链',
}

/** id → 分类。显式表优先；未知平台按取流协议兜底。 */
const CATEGORY_BY_ID: Record<string, PlatformCategoryKey> = {
  douyin: 'domestic',
  stripchat: 'overseas',
  chaturbate: 'overseas',
  cam4: 'overseas',
  camsoda: 'overseas',
  amateurtv: 'overseas',
  pandatv: 'overseas',
  soop: 'overseas',
  bigo: 'overseas',
  fc2: 'overseas',
  baoyu: 'private',
  duocai: 'private',
  generic: 'direct',
}

/** 平台分类：显式表优先，未知平台按协议形态兜底。 */
export function platformCategoryOf(p: { id: string; protocols?: string[] }): PlatformCategoryKey {
  const byId = CATEGORY_BY_ID[p.id]
  if (byId) return byId
  const protos = p.protocols ?? []
  if (protos.includes('direct')) return 'direct'
  if (protos.includes('webrtc')) return 'private'
  return 'overseas'
}

/** 平台下拉的展示顺序：这几个固定排最前，其余保持后端下发顺序。 */
const PLATFORM_SORT_ORDER: string[] = ['stripchat', 'fc2', 'pandatv', 'soop', 'bigo']

/** 排序权重：命中固定顺序返回下标，其余统一排到最后。 */
export function platformRank(id: string): number {
  const i = PLATFORM_SORT_ORDER.indexOf(id)
  return i === -1 ? PLATFORM_SORT_ORDER.length : i
}

/* ───────────────────────────────────────────────────── logo ── */

type LogoModule = StaticImageData | string

const PLATFORM_LOGO: Record<string, LogoModule> = {
  douyin,
  stripchat,
  baoyu,
  duocai,
  bigo,
  fc2,
  chaturbate,
  cam4,
  camsoda,
  amateurtv,
  pandatv,
  soop,
}

const FULL_BLEED_ICONS = new Set(['baoyu', 'duocai', 'soop'])
const WIDE_ICONS = new Set(['fc2'])

/** 平台 logo 的 src；没收录返回空串。 */
export function platformLogo(id: string): string {
  const m = PLATFORM_LOGO[id]
  if (!m) return ''
  return typeof m === 'string' ? m : m.src
}

export function isFullBleedLogo(id: string): boolean {
  return FULL_BLEED_ICONS.has(id)
}

/** 图标容器宽度 class：默认方形容器，横幅型放宽；large 给监控列表用大一号。 */
export function platformLogoWidth(id: string, large = false): string {
  if (WIDE_ICONS.has(id)) return large ? 'w-16' : 'w-14'
  return large ? 'w-10' : 'w-8'
}

/* ───────────────────────────────────────────── 展示文案差异 ── */

/** 在线大厅态短文案：默认「在线」，个别平台用「大厅」。 */
export function lobbyStatusLabel(platform: string): string {
  return platform === 'stripchat' ? '公开秀' : '在线'
}

/** 平台错误码前缀 → 易懂短文案（未命中返回空串，由通用错误字典继续兜底）。 */
export function platformErrorLabel(code: string): string {
  if (code.startsWith('bigo')) return 'BIGO 接口异常'
  return ''
}

/* ───────────────────────────────────────── 平台配置字段展示 ── */

/** 字段 key → 中文标签（对照旧 web 的 FIELD_LABELS）。 */
const FIELD_LABELS: Record<string, string> = {
  username: '账号',
  password: '密码',
  app_id: '应用 ID',
  quality: '清晰度',
  preferred_codec: '优先编码',
  language: '地区 / 语言',
  cookie: 'Cookie',
  host: '接口域名',
  preferred_resolution: '目标画质',
  prefers_higher_resolution: '画质回退方向',
  mouflon_keys: 'MOUFLON 密钥',
}

/** 下拉项 value → 中文名（后端只给裸值）。 */
const OPTION_LABELS: Record<string, string> = {
  origin: '原画（最高码率）',
  uhd: '超高清',
  hd: '高清',
  sd: '标清',
  ld: '流畅（最低）',
  '': '自动（最高可用）',
  '150Kbps': '150K',
  '400Kbps': '400K',
  '1.2Mbps': '1.2M',
  '2Mbps': '2M',
  '3Mbps': '3M（最高）',
  sound: '纯音频',
  h264: 'H.264（兼容最好）',
  h265: 'H.265（更省带宽）',
  auto: '自动（服务端选最优）',
  'en-US': '英文 en-US（国际主播池）',
  'zh-CN': '中文 zh-CN（含国内主播）',
  true: '优先取高',
  false: '优先取低',
  '0': '不限制',
  '2160': '2160p',
  '1440': '1440p',
  '1080': '1080p',
  '720': '720p',
  '540': '540p',
  '480': '480p',
  '360': '360p',
  '240': '240p',
}

export function platformFieldLabel(f: PlatformField): string {
  return f.label || FIELD_LABELS[f.key] || f.key
}

export function platformFieldOptions(f: PlatformField): Array<{ value: string; label: string }> {
  return (f.options ?? []).map((o) => ({
    value: o,
    label: f.option_labels?.[o] ?? OPTION_LABELS[o] ?? o,
  }))
}

export function platformSelectValue(f: PlatformField, cur: string): string {
  return f.options?.includes(cur) ? cur : f.default || f.options?.[0] || ''
}
