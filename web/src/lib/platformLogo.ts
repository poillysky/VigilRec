/**
 * 平台品牌 logo：原 Vue 版 web/src/assets 那套图，按平台 id 一一对应。
 *
 * - 未收录的平台返回空串，调用方回退首字头像；
 * - FULL_BLEED：自带底色的整图 App 图标，铺满容器（object-cover）；
 * - WIDE：横幅型品牌图（宽高比 > 2），方形容器里会被压成一条，需要放宽容器。
 */
import type { StaticImageData } from 'next/image'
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

/** 图标容器宽度 class：默认 32px 方形容器，fc2 横幅放宽到 56px；large 给监控列表用大一号。 */
export function platformLogoWidth(id: string, large = false): string {
  if (WIDE_ICONS.has(id)) return large ? 'w-16' : 'w-14'
  return large ? 'w-10' : 'w-8'
}
