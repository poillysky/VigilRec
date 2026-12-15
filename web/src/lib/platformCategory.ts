/**
 * 平台分类（国内 / 海外 / 私密 / 直链）。
 *
 * 分类不由后端下发：能力矩阵只登记协议形态（form），不登记地域与商业属性，
 * 所以在这里按平台 id 维护唯一一份映射；未知平台按取流协议兜底。
 * 「监控 - 添加房间」的平台维度下拉与「系统设置 - 平台管理」分组共用本模块，
 * 新增平台只改这里，避免两处映射漂移。
 */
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

/** id → 分类。显式表优先，保证「抖音进国内、Stripchat 进海外」这类判断稳定。 */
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

/** 平台分类：显式表优先，未知平台按协议形态兜底（直链→直链，WebRTC/私有加密→私密，其余→海外）。 */
export function platformCategoryOf(p: { id: string; protocols?: string[] }): PlatformCategoryKey {
  const byId = CATEGORY_BY_ID[p.id]
  if (byId) return byId
  const protos = p.protocols ?? []
  if (protos.includes('direct')) return 'direct'
  if (protos.includes('webrtc')) return 'private'
  return 'overseas'
}

/** 平台下拉的展示顺序：这几个固定排最前，其余保持后端下发顺序跟在后面。 */
const PLATFORM_SORT_ORDER: string[] = ['stripchat', 'fc2', 'pandatv', 'soop', 'bigo']

/** 排序权重：命中固定顺序返回下标，其余统一排到最后。 */
export function platformRank(id: string): number {
  const i = PLATFORM_SORT_ORDER.indexOf(id)
  return i === -1 ? PLATFORM_SORT_ORDER.length : i
}
