<!-- 主页面 4：系统设置（版式照搬 girlscam SystemView）。
     左侧 w-44 分区导航 + 右侧滚动内容 + 顶部未保存提示条。
     内容 = 平台凭据 + 域 Profile + recorder / record / net / output / post / observe / monitor 段
     + 磁盘水位 + 鉴权 + 通知中心。所有字段走单字段更新（不整份 PUT）。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useAppStore } from '../stores/app'
import { api } from '../api/client'
import SelDropdown from '../components/SelDropdown.vue'
import RuntimeTopology from '../components/RuntimeTopology.vue'
import SwToggle from '../components/SwToggle.vue'
import FieldRow from '../components/FieldRow.vue'
import PlatformConfigModal from '../components/PlatformConfigModal.vue'
import ProxyConfigModal from '../components/ProxyConfigModal.vue'
import CacheModal from '../components/CacheModal.vue'
import { describeError, ui } from '../stores/ui'
import { resetAuthCache } from '../router'
import {
  PLATFORM_CATEGORY_ORDER,
  platformCategoryOf,
  type PlatformCategoryKey,
} from '../platformCategory'
import douyinIcon from '../assets/douyin.png'
import stripchatIcon from '../assets/stripchat.svg'
import baoyuIcon from '../assets/baoyu.png'
import duocaiIcon from '../assets/duocai.png'
import bigoIcon from '../assets/bigo.png'
import fc2Icon from '../assets/fc2.png'
import chaturbateIcon from '../assets/chaturbate.png'
import cam4Icon from '../assets/cam4.png'
import camsodaIcon from '../assets/camsoda.png'
import amateurtvIcon from '../assets/amateurtv.png'
import pandatvIcon from '../assets/pandatv.png'
import type {
  AlertStatus,
  AlertTestResult,
  BaoyuTokenState,
  CacheStatus,
  CoverStat,
  DiskEntry,
  InfoResponse,
  Platform,
  ProxyProbeReply,
  ProxyStatus,
} from '../api/types'

const store = useAppStore()

const settings = computed(() => store.settings as Record<string, unknown>)

function obj(v: unknown): Record<string, unknown> {
  return v && typeof v === 'object' ? (v as Record<string, unknown>) : {}
}
function section(name: string): Record<string, unknown> {
  return obj(settings.value[name])
}
function str(sec: string, key: string): string {
  const v = section(sec)[key]
  return typeof v === 'string' ? v : ''
}
function num(sec: string, key: string, fallback = 0): number {
  const v = section(sec)[key]
  return typeof v === 'number' ? v : fallback
}
function flag(sec: string, key: string): boolean {
  return section(sec)[key] === true
}
/** 按点号路径取数值：用于 `recorder.flv.*` 这类二级分组字段。 */
function numPath(field: string, fallback = 0): number {
  const v = readPath(field)
  return typeof v === 'number' ? v : fallback
}

/** 脏字段集合：改了但还没提交的字段名，用于顶部提示条。 */
const dirty = ref<Set<string>>(new Set())
const drafts = ref<Record<string, string>>({})
/** 顶部「保存」进行中，防重复点击。 */
const saving = ref(false)

function draft(field: string, value: string | number): string {
  return drafts.value[field] ?? String(value)
}
function setDraft(field: string, value: string): void {
  drafts.value[field] = value
  dirty.value = new Set(dirty.value).add(field)
}

/** 按点号路径读当前配置值，用来判断该字段提交成数字还是字符串。 */
function readPath(field: string): unknown {
  let cur: unknown = settings.value
  for (const p of field.split('.')) {
    if (cur && typeof cur === 'object') cur = (cur as Record<string, unknown>)[p]
    else return undefined
  }
  return cur
}

/** 顶部「保存」：把所有未提交的草稿一次性提交。
    数字字段（配置里本来就是 number）转 number 提交，其余按 trim 后的字符串提交。
    逐字段走 updateField，后端乐观锁按字段粒度校验，一个字段冲突不影响其它字段。 */
async function saveAll(): Promise<void> {
  const fields = [...dirty.value]
  if (!fields.length) {
    ui.toast('没有需要保存的改动', 'info')
    return
  }
  saving.value = true
  let ok = 0
  const failed: string[] = []
  for (const f of fields) {
    const raw = drafts.value[f]
    if (raw === undefined) continue
    const isNum = typeof readPath(f) === 'number'
    if (isNum && (!Number.isFinite(Number(raw)) || Number(raw) < 0)) {
      failed.push(f)
      ui.warn(`${f}：请输入非负数字`)
      continue
    }
    try {
      await store.updateField(f, isNum ? Math.trunc(Number(raw)) : raw.trim())
      delete drafts.value[f]
      dirty.value.delete(f)
      ok += 1
    } catch (e) {
      failed.push(f)
      ui.err(`${f}：${describeError(e)}`)
    }
  }
  dirty.value = new Set(dirty.value)
  saving.value = false
  if (ok && !failed.length) ui.ok(`已保存 ${ok} 项`)
  else if (ok) ui.warn(`已保存 ${ok} 项，${failed.length} 项失败`)
  else if (failed.length) ui.err(`${failed.length} 项保存失败`)
}

async function setField(field: string, value: unknown): Promise<void> {
  try {
    await store.updateField(field, value)
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}

const browserProfiles = [
  { value: 'chrome', label: 'Chrome' },
  { value: 'safari', label: 'Safari' },
  { value: 'firefox', label: 'Firefox' },
]
const mergeModes = [
  { value: 'parts', label: '按片数' },
  { value: 'duration', label: '按时长大小' },
]
const mergeMethodOptions = [
  { value: 'copy', label: '直拼（快·无损）' },
  { value: 'reencode', label: '重编（最丝滑）' },
]
const mergeOn = computed(() => flag('output', 'archive_merge_enabled'))
const mergeDuration = computed(() => str('output', 'archive_merge_mode') === 'duration')
const deleteSource = computed({
  get: () => !flag('output', 'keep_source'),
  set: (v: boolean) => setField('output.keep_source', !v),
})

// ---------------------------------------------------------------- 平台管理

/** 平台分类：对齐旧版 SystemView 的 PLATFORM_CATEGORIES（国内 / 海外 / 私密 / 直连）。
    分类映射与「监控 - 添加房间」共用 `platformCategory.ts`，这里只维护标题与配色。 */
interface PlatformCategory {
  key: PlatformCategoryKey
  title: string
  dot: string
  grad: string
  items: Platform[]
}
const PLATFORM_CATEGORY_TITLES: Record<PlatformCategoryKey, string> = {
  domestic: '国内平台',
  overseas: '海外平台',
  private: '私密平台',
  direct: '直连 / 通用',
}
const PLATFORM_CATEGORY_STYLE: Record<PlatformCategoryKey, { dot: string; grad: string }> = {
  domestic: { dot: 'bg-rose-400', grad: 'from-rose-500 to-orange-500' },
  overseas: { dot: 'bg-blue-400', grad: 'from-blue-500 to-cyan-500' },
  private: { dot: 'bg-violet-400', grad: 'from-violet-500 to-fuchsia-500' },
  direct: { dot: 'bg-slate-400', grad: 'from-slate-500 to-slate-700' },
}
const PLATFORM_CATEGORIES: Array<{
  key: PlatformCategoryKey
  title: string
  dot: string
  grad: string
}> = PLATFORM_CATEGORY_ORDER.map((key) => ({
  key,
  title: PLATFORM_CATEGORY_TITLES[key],
  ...PLATFORM_CATEGORY_STYLE[key],
}))
/** 平台真实品牌图标；没收录的返回空串，模板回退到首字头像。 */
const PLATFORM_ICONS: Record<string, string> = {
  douyin: douyinIcon,
  stripchat: stripchatIcon,
  baoyu: baoyuIcon,
  duocai: duocaiIcon,
  bigo: bigoIcon,
  fc2: fc2Icon,
  chaturbate: chaturbateIcon,
  cam4: cam4Icon,
  camsoda: camsodaIcon,
  amateurtv: amateurtvIcon,
  pandatv: pandatvIcon,
}
/** 自带底色的整图图标（App 图标），铺满容器而不是白底留白。 */
const FULL_BLEED_ICONS = new Set(['baoyu', 'duocai'])
/** 横幅型品牌图（宽高比 > 2）：方形容器里会被压成一条，需要放宽容器。 */
const WIDE_ICONS = new Set(['fc2'])
function isFullBleed(id: string): boolean {
  return FULL_BLEED_ICONS.has(id)
}
function iconWidth(id: string, square: string): string {
  return WIDE_ICONS.has(id) ? 'w-14' : square
}
function platformIcon(id: string): string {
  return PLATFORM_ICONS[id] ?? ''
}

/**
 * 会员登录型平台的实时登录态（member / guest / none）。
 * 卡片凭据徽章据此区分「会员登录 / 游客登录 / 未登录」三态，
 * 而不是只看「有没有填账号密码」。
 */
const loginStateMap = ref<Record<string, 'member' | 'guest' | 'none'>>({})

/** 拉取所有会员登录平台的实时登录态（鲍鱼 / 多彩各自有 /state 端点）。 */
async function loadLoginStates(): Promise<void> {
  const loaders: Record<string, () => Promise<BaoyuTokenState>> = {
    baoyu: api.baoyuState,
    duocai: api.duocaiState,
  }
  const ids = (store.platforms || [])
    .filter((p) => p.capabilities?.login && loaders[p.id])
    .map((p) => p.id)
  await Promise.all(
    ids.map(async (id) => {
      try {
        const st = await loaders[id]()
        loginStateMap.value = { ...loginStateMap.value, [id]: st.active }
      } catch {
        // 读不到就保持原值（不把「读失败」误显示成未登录）。
      }
    }),
  )
}

/**
 * 平台卡片「凭据状态」徽章。三种口径：
 * - 会员登录平台（`capabilities.login`，如鲍鱼/多彩）：读实时登录态，区分
 *   「会员登录 / 游客登录 / 未登录」；
 * - Cookie 型平台（字段里有 `cookie`，如 BIGO/FC2）：区分「Cookie 已填 / 缺 Cookie /
 *   免凭据」——填了就该显示已填，不能因为「不强制凭据」就一律说免凭据；
 * - 其余：真·免凭据。
 */
function credBadge(p: Platform): { text: string; cls: string } {
  const hasCookieField = (p.fields || []).some((f) => f.key === 'cookie')
  if (p.capabilities?.login) {
    const active = loginStateMap.value[p.id]
    if (active === 'member') return { text: '会员登录', cls: 'bg-emerald-50 text-emerald-600' }
    if (active === 'guest') return { text: '游客登录', cls: 'bg-sky-50 text-sky-600' }
    if (active === 'none') return { text: '未登录', cls: 'bg-amber-50 text-amber-600' }
    // 登录态还没拉到：退回到「是否填了凭据」的近似。
    return p.has_credential
      ? { text: '会员登录', cls: 'bg-emerald-50 text-emerald-600' }
      : { text: '未登录', cls: 'bg-amber-50 text-amber-600' }
  }
  if (hasCookieField) {
    if (p.has_credential) return { text: 'Cookie 已填', cls: 'bg-emerald-50 text-emerald-600' }
    return p.needs_credential
      ? { text: '缺 Cookie', cls: 'bg-amber-50 text-amber-600' }
      : { text: '免凭据', cls: 'bg-slate-100 text-slate-500' }
  }
  if (!p.needs_credential) return { text: '免凭据', cls: 'bg-slate-100 text-slate-500' }
  return p.has_credential
    ? { text: '凭据已填', cls: 'bg-emerald-50 text-emerald-600' }
    : { text: '缺凭据', cls: 'bg-amber-50 text-amber-600' }
}

/** 真正的直播平台（有房间号）。`kind: 'transport'` 的是收流通道，见「取流协议」。 */
const platformList = computed(() => store.platforms.filter((p) => (p.kind ?? 'platform') === 'platform'))
/** 收流通道（目前只有 Agora）。没有房间号概念，靠链接自带 app_id/channel/token。 */
const transportList = computed(() => store.platforms.filter((p) => p.kind === 'transport'))
/** 平台卡片自定义顺序：命中列表的按此先后，未命中的排后面（保持后端原序）。 */
const PLATFORM_ORDER = ['stripchat', 'fc2', 'pandatv', 'bigo']
function orderRank(id: string): number {
  const i = PLATFORM_ORDER.indexOf(id)
  return i === -1 ? PLATFORM_ORDER.length : i
}
const platformGroups = computed<PlatformCategory[]>(() =>
  PLATFORM_CATEGORIES.map((c) => ({
    ...c,
    items: platformList.value
      .filter((p) => platformCategoryOf(p) === c.key)
      .slice()
      .sort((a, b) => orderRank(a.id) - orderRank(b.id)),
  })),
)
/** 直播平台解密：沿用平台管理的分类分组，但不放「通用直链」（它不是平台）。 */
const decryptGroups = computed<PlatformCategory[]>(() =>
  platformGroups.value
    .map((g) => ({ ...g, items: g.items.filter((p) => p.id !== 'generic') }))
    .filter((g) => g.items.length > 0),
)

interface CrackStep {
  t: string
  d?: string
}
/** 每个平台的真实破解取流链路，按实现路径逐步写（不是通用模板）。 */
const CRACK_STEPS: Record<string, CrackStep[]> = {
  douyin: [
    { t: '房间页取参' },
    { t: '风控签名', d: 'a_bogus 签名 + ttwid/msToken' },
    { t: '解析取流', d: 'origin 主档 + 多清晰度 map' },
    { t: '线路探测', d: 'HEAD 探测 origin→hd→sd，只降不升' },
    { t: '拉分片', d: '并发下载分片' },
    { t: '落盘', d: '原样直写，不转码' },
  ],
  stripchat: [
    { t: '页面解析', d: '多 TLD + ECH 取 master m3u8' },
    { t: '选档', d: '按带宽/分辨率上限选 variant' },
    { t: '读加密标记', d: '识别 #EXT-X-MOUFLON 的 pkey' },
    { t: '密钥变换', d: '反转 → 补= → Base64 → XOR' },
    { t: '还原地址', d: '解出真实分片 URL，走 CDN' },
    { t: '落盘', d: '解密后直写，不转码' },
  ],
  bigo: [
    { t: '取房间信息', d: 'getInternalStudioInfo，siteId 定位房间' },
    { t: '取 HLS 地址', d: 'hls_src 优先，回退 cdn_src' },
    { t: '读保护标记', d: '识别 #EXT-X-BIGO-WEB-PROTECTION 的 SEED' },
    { t: '还原段头', d: '前两包前 16 字节 xorshift XOR' },
    { t: '拉分片', d: '并发下载' },
    { t: '落盘', d: '原样直写，不转码' },
  ],
}

/** 鲍鱼是聚合平台，真正按子平台（plat_id）分流；这里逐个子平台列破解链路。 */
interface BaoyuChild {
  code: string
  name: string
  route: string
  steps: CrackStep[]
}
const BAOYU_CHILDREN: BaoyuChild[] = [
  {
    code: '474',
    name: '密语',
    route: 'Agora RTC',
    steps: [
      { t: '取 token', d: 'encrypt_ext 直给，006/007 前缀内嵌 appid' },
      { t: 'join', d: 'Agora join_v3，string_uid=true' },
      { t: 'RTP 组帧', d: '收包重组 fMP4' },
      { t: '落盘', d: '直写，不转码' },
    ],
  },
  {
    code: '475',
    name: 'Swag',
    route: 'Agora RTC',
    steps: [
      { t: '取 token', d: 'encrypt_ext 直给，内嵌 appid' },
      { t: 'join', d: 'Agora join_v3，string_uid=true' },
      { t: 'RTP 组帧', d: '收包重组 fMP4' },
      { t: '落盘', d: '直写，不转码' },
    ],
  },
  {
    code: '449',
    name: '半糖',
    route: 'Agora RTC',
    steps: [
      { t: '选频道', d: 'channel = real_room_id' },
      { t: '签 token', d: 'token 留空，由 manager kiwi 签发，uid=0' },
      { t: 'RTP 组帧', d: '收包重组 fMP4' },
      { t: '落盘', d: '直写，不转码' },
    ],
  },
  {
    code: '383',
    name: '小妲己',
    route: '私有 FLV',
    steps: [
      { t: '取私链', d: 'getPrivateLimit 带 Bearer token' },
      { t: '解响应', d: 'base64 + md5hex(token) 派生 key/iv' },
      { t: '拉 FLV', d: '失败回退通用 play_url' },
      { t: '落盘', d: '原样直写，不转码' },
    ],
  },
  {
    code: '440',
    name: '番茄',
    route: '私有 HLS',
    steps: [
      { t: '取 m3u8', d: 'play_url，key_mode=Baoyu' },
      { t: '还原 key', d: '33B 密文：_ALPHA 位移 + md5 魔数' },
      { t: '拉分片', d: '分片下载并解密' },
      { t: '落盘', d: '直写，不转码' },
    ],
  },
  {
    code: '*',
    name: '其它',
    route: '后缀透传',
    steps: [
      { t: '识别', d: '按 play_url 后缀判 .flv / .m3u8' },
      { t: '直拉', d: '走通用下载引擎' },
      { t: '落盘', d: '原样直写，不转码' },
    ],
  },
]
/**
 * WebRTC（Agora）收流链路：Agora 是 transport 不是平台（没有房间号概念），
 * 不在 platformList 里，所以在破解页单独画一条完整拓扑。
 *
 * 前半段是 kiwi 签名（8003 引导 → 9875 KCP → WS 混淆 → 登录 → 签 token），
 * 后半段是媒体面（join → SRTP 解包 → 组帧），最终与直链共用零转码落盘。
 */
const WEBRTC_STEPS: CrackStep[] = [
  { t: '取频道' },
  { t: 'UDP 引导' },
  { t: 'KCP 隧道' },
  { t: 'WS 混淆' },
  { t: '身份登录' },
  { t: '签 token' },
  { t: 'Agora join' },
  { t: 'SRTP 解包' },
  { t: '组帧落盘' },
]

function crackSteps(p: Platform): CrackStep[] {
  const known = CRACK_STEPS[p.id]
  if (known) return known
  if (p.needs_webrtc) {
    return [
      { t: '信令鉴权', d: '取 app_id / channel / token' },
      { t: 'join', d: 'join_v3 等 ssrcId' },
      { t: 'RTP 组帧', d: '收包重组为 fMP4' },
      { t: '落盘', d: '直写，不转码' },
    ]
  }
  if (p.needs_crypto_module) {
    return [
      { t: '解析列表', d: '取 m3u8 与密钥 URI' },
      { t: '专用解密', d: '按密钥变换规律还原' },
      { t: '拉分片', d: '下载并解密分片' },
      { t: '落盘', d: '直写，不转码' },
    ]
  }
  if (p.is_hls) {
    return [
      { t: '解析列表', d: 'm3u8 选档' },
      { t: '拉分片', d: '并发下载分片' },
      { t: '落盘', d: '直写，不转码' },
    ]
  }
  return [
    { t: '探测', d: 'HEAD 校验直链' },
    { t: '下载', d: '按字节流拉取' },
    { t: '落盘', d: '原样写入' },
  ]
}

// ---------------------------------------------------------------- 平台凭据

const editingPlatform = ref<Platform | null>(null)
const platformSaving = ref(false)

const platformSettings = computed<Record<string, unknown>>(() => {
  const cfg = obj(settings.value.platforms_cfg) as Record<string, Record<string, unknown>>
  if (!editingPlatform.value) return {}
  return cfg[editingPlatform.value.id] ?? {}
})

function openPlatform(p: Platform): void {
  editingPlatform.value = p
}

/**
 * 鲍鱼二级弹窗勾选房间后批量建房间。
 *
 * 房间链接形态是 `子平台ID/房间ID`（如 `383/4306222`），由后端
 * `crates/sources/src/adapters/baoyu.rs` 的 `matches()` 解析。
 * 逐个建而不是并发：`createRoom` 会推进配置版本号，并发必有一半撞 409。
 */
async function addBaoyuRooms(items: Array<{ url: string; name: string }>): Promise<void> {
  // 平台 id 从当前编辑中的平台取：鲍鱼=baoyu，多彩=duocai（二者选房弹窗共用）。
  const platform = editingPlatform.value?.id === 'duocai' ? 'duocai' : 'baoyu'
  let ok = 0
  let fail = 0
  for (const it of items) {
    try {
      await store.createRoom({ url: it.url, platform, name: it.name })
      ok += 1
    } catch {
      fail += 1
    }
  }
  if (fail === 0) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok === 0) ui.err(`${fail} 个房间都没添加成功`)
  else ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  editingPlatform.value = null
}

async function savePlatform(patch: Record<string, unknown>): Promise<void> {
  const p = editingPlatform.value
  if (!p) return
  platformSaving.value = true
  try {
    // 每个字段单独走单字段更新：整对象覆盖会丢掉并发改的其它字段。
    //
    // 只提交**真的变了**的字段：一次点击会遍历五六个字段，其中大多数用户没碰，
    // 提交「未改动」会白拿一次乐观锁号（每次写都 bump），后面的字段必然撞上
    // 前面刚推进的版本号——这是「明明只改了一个值却报版本冲突」的来源。
    const before = platformSettings.value
    const changed = Object.entries(patch).filter(([key, value]) => {
      const old = (before as Record<string, unknown>)[key]
      // 密文字段后端只回 `***`，用户没碰时草稿里也是 `***` 或空串。
      // 两种「没改」都要跳过，否则留空保存会把已存的密码/Token 清掉。
      if (typeof old === 'string' && old.includes('***')) {
        const next = String(value ?? '').trim()
        return next !== '' && next !== old
      }
      // 对象字段（如聚合平台的 `sub_proxies`）不能走 String 比较：
      // 两边都是 `[object Object]`，改了也永远判「没变」。
      if (typeof value === 'object' || typeof old === 'object') {
        return JSON.stringify(old ?? null) !== JSON.stringify(value ?? null)
      }
      return String(old ?? '') !== String(value ?? '')
    })
    if (!changed.length) {
      editingPlatform.value = null
      return
    }
    for (const [key, value] of changed) {
      await store.updateField(`platforms_cfg.${p.id}.${key}`, value)
    }
    ui.ok('平台配置已保存')
    editingPlatform.value = null
    await store.refreshPlatforms()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    platformSaving.value = false
  }
}

// ---------------------------------------------------------------- 磁盘水位

function fmtBytes(n: number | undefined | null): string {
  if (n === undefined || n === null) return '—'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let v = n
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`
}
function usedPct(e: DiskEntry): number {
  return typeof e.used_pct === 'number' ? e.used_pct : 0
}
function levelOf(e: DiskEntry): string {
  return typeof e.level === 'string' ? e.level : 'ok'
}
/** 磁盘角色中文名：staging 暂存 / archive 归档，未知原样返回。 */
function roleLabel(role: string | undefined): string {
  if (role === 'staging') return '暂存目录'
  if (role === 'archive') return '归档目录'
  if (role === 'data') return '数据目录'
  return role || '磁盘'
}
function barCls(e: DiskEntry): string {
  const lv = levelOf(e)
  if (lv === 'stop') return 'bg-red-500'
  if (lv === 'warn') return 'bg-amber-500'
  return 'bg-blue-500'
}
// ---------------------------------------------------------------- 负载 KPI

const info = ref<InfoResponse | null>(null)
const cpuPct = computed(() => Math.round((store.load?.cpu ?? 0) * 100))
const memPct = computed(() => {
  const l = store.load
  if (!l || !l.mem_total) return 0
  return Math.round((l.mem_used / l.mem_total) * 100)
})

// ---- 磁盘水位聚合（多域多盘取最紧的那块）
const primaryDisk = computed<DiskEntry | null>(() => {
  const list = store.disk
  if (!list.length) return null
  return list.find((d) => d.role === 'staging') ?? list[0]
})
const maxUsedPct = computed(() => {
  const list = store.disk
  if (!list.length) return 0
  return Math.max(...list.map((d) => usedPct(d)))
})
const diskBad = computed(() => !!store.sys?.disk_low || store.disk.some((d) => levelOf(d) === 'stop') || maxUsedPct.value >= 85)
const diskWarn = computed(() => !diskBad.value && (store.disk.some((d) => levelOf(d) === 'warn') || maxUsedPct.value >= 70))
const diskCls = computed(() => (diskBad.value ? 'text-red-600' : diskWarn.value ? 'text-amber-600' : 'text-green-600'))
const freeGB = computed(() => (primaryDisk.value?.free ?? 0) / 1073741824)
const totalGB = computed(() => (primaryDisk.value?.total ?? 0) / 1073741824)
const usedGB = computed(() => Math.max(0, totalGB.value - freeGB.value))

// ---- 运行状态 KPI（/api/system + /api/stats 真值）
interface Kpi {
  k: string
  v: string | number
  c: string
  sub?: string
  hint?: string
  onClick?: () => void
}

// ---------------------------------------------------------------- 运行时缓存
//
// 「缓存」= `data/` 下可再生的 ML 样本/模型 + CDN 选路评分账，删掉只丢学习进度，
// 不碰录像与状态库。占用走 `/api/cache`，清理走 `/api/cache/clear`。
const cache = ref<CacheStatus | null>(null)
const cacheBusy = ref(false)
/** 缓存详情弹窗开关（KPI「缓存」卡片点开）。 */
const cacheOpen = ref(false)
async function loadCache(): Promise<void> {
  try {
    cache.value = await api.cache()
  } catch {
    cache.value = null
  }
}
async function clearCache(): Promise<void> {
  const ok = await ui.confirm({
    title: '清理缓存',
    message: '清空 CDN 选路样本、开播规律样本与两个预测模型？只影响学习进度，不会删除任何录像。',
    confirmText: '清理',
    danger: true,
  })
  if (!ok) return
  cacheBusy.value = true
  try {
    const r = await api.clearCache()
    ui.toast({ message: `已清理 ${fmtBytes(r.freed_bytes)}（${r.removed} 个文件）`, kind: 'ok' })
    await loadCache()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    cacheBusy.value = false
  }
}
// ---------------------------------------------------------------- 封面缓存
//
// 各平台封面统一走 `/api/cover?u=<原 URL>`，后端取一次落盘 `data/covers/`。
// 与上面的「运行时缓存」分开：那个删了会丢学习进度，这个删了只是下次重取，
// 风险不对等，所以单独一个按钮、单独一段说明。
const covers = ref<CoverStat | null>(null)
const coversBusy = ref(false)
async function loadCovers(): Promise<void> {
  try {
    covers.value = await api.coverStat()
  } catch {
    covers.value = null
  }
}
async function clearCovers(): Promise<void> {
  const ok = await ui.confirm({
    title: '清空封面缓存',
    message: '删除已缓存的平台封面图？下次打开列表会重新向外站取一次，不影响任何配置与录像。',
    confirmText: '清空',
    danger: true,
  })
  if (!ok) return
  coversBusy.value = true
  try {
    await api.clearCovers()
    ui.toast({ message: '封面缓存已清空', kind: 'ok' })
    await loadCovers()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    coversBusy.value = false
  }
}

const kpis = computed<Kpi[]>(() => {
  const sv = store.sys
  const st = store.stats
  const roomsTotal = sv?.rooms_total ?? store.rooms.length
  const recording = sv?.rooms_recording ?? 0
  const live = sv?.rooms_live ?? 0
  const failed = sv?.rooms_failed ?? 0
  const memSub = store.load && store.load.mem_total ? `${fmtBytes(store.load.mem_used)} / ${fmtBytes(store.load.mem_total)}` : '采样中'
  return [
    { k: 'CPU', v: `${cpuPct.value}%`, c: cpuPct.value > 85 ? 'text-red-600' : cpuPct.value > 60 ? 'text-amber-600' : 'text-slate-800', sub: `主进程 ${(proc.value?.main_cpu ?? 0).toFixed(1)}%`},
    { k: '内存', v: `${memPct.value}%`, c: memPct.value > 85 ? 'text-red-600' : memPct.value > 60 ? 'text-amber-600' : 'text-slate-800', sub: memSub},
    {
      k: '缓存',
      v: fmtBytes((cache.value?.bytes ?? 0) + (covers.value?.bytes ?? 0)),
      c: 'text-indigo-600',
      sub: `${(cache.value?.files ?? 0) + (covers.value?.files ?? 0)} 个文件 · 点击查看`,
      hint: '点击查看与清理各类缓存',
      onClick: () => { cacheOpen.value = true; void loadCache(); void loadCovers() },
    },
    { k: '房间总数', v: roomsTotal, c: 'text-slate-800', sub: `并发上限 ${sv?.max_concurrent ?? '—'}`},
    { k: '正在录制', v: recording, c: recording ? 'text-green-600' : 'text-slate-500', sub: `活跃会话 ${st?.sessions.active ?? 0}`},
    { k: '在播', v: live, c: live ? 'text-emerald-600' : 'text-slate-500', sub: `离线 ${Math.max(0, roomsTotal - live)}`},
    { k: '失败房间', v: failed, c: failed ? 'text-red-600' : 'text-slate-500', sub: `暂停 ${sv?.rooms_paused ?? 0}`},
    { k: '运行时长', v: fmtUptime((sv?.uptime ?? 0) * 1000), c: 'text-slate-800', sub: `v${info.value?.version ?? '—'} · ${store.sseState}`},
  ]
})

const recKpis = computed(() => {
  const r = store.stats?.recordings
  const post = store.stats?.post
  return [
    { k: '录制总数', v: r?.total ?? 0, c: 'text-slate-800'},
    { k: '成功', v: r?.finished ?? 0, c: (r?.finished ?? 0) ? 'text-green-600' : 'text-slate-500'},
    { k: '累计大小', v: fmtBytes(r?.total_size ?? 0), c: 'text-slate-800'},
    { k: '累计时长', v: fmtDur((r?.total_duration ?? 0) * 1000), c: 'text-slate-800'},
    { k: '会话总数', v: store.stats?.sessions.total ?? 0, c: 'text-slate-800'},
    { k: '断流缺口', v: r?.total_gaps ?? 0, c: (r?.total_gaps ?? 0) ? 'text-amber-600' : 'text-slate-500'},
    { k: '后处理完成', v: post?.completed ?? 0, c: 'text-indigo-600'},
    { k: '后处理失败', v: post?.failed ?? 0, c: (post?.failed ?? 0) ? 'text-red-600' : 'text-slate-500'},
  ]
})

// ---------------------------------------------------------------- 告警渠道
//
// 24h 无人值守下最危险的失败不是「录不到」，而是「录不到还没人知道」。
// `alert.channels` 为空时后端会照常跑，但所有 notify 事件都只进通知中心、
// 不出机器——概览页必须把「告警未配置」当红灯显示，否则用户以为配好了。
const alert = ref<AlertStatus | null>(null)
const alertBusy = ref(false)
async function loadAlert(): Promise<void> {
  try {
    alert.value = await api.alertStatus()
  } catch {
    alert.value = null
  }
}
const alertConfigured = computed(() => !!store.sys?.alert_enabled)
const alertCls = computed(() => (alertConfigured.value ? 'text-green-600' : 'text-red-600'))
const alertSub = computed(() => {
  const a = alert.value
  if (!a) return '读取中…'
  if (!a.channels) return '未配置渠道 · 无外部告警'
  const fail = a.failed ? ` · 失败 ${a.failed}` : ''
  return `${a.channels} 个渠道 · 已发 ${a.sent}${fail}`
})
/** 测试结果按 `label` 索引，模板里逐渠道显示对勾/叉。 */
const alertTested = ref<Record<string, AlertTestResult>>({})
async function testAlert(): Promise<void> {
  alertBusy.value = true
  alertTested.value = {}
  try {
    const r = await api.alertTest()
    const map: Record<string, AlertTestResult> = {}
    for (const it of r.results) map[it.label] = it
    alertTested.value = map
    if (!r.channels) {
      ui.warn(r.hint ?? '尚未配置任何告警渠道')
    } else if (r.ok) {
      ui.ok(`${r.channels} 个渠道全部收到测试消息`)
    } else {
      const bad = r.results.filter((x) => !x.ok).length
      ui.err(`${bad}/${r.channels} 个渠道测试失败`)
    }
    await loadAlert()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    alertBusy.value = false
  }
}

// ---------------------------------------------------------------- 告警配置编辑
//
// `GET /api/config` 把 `alert.webhook` 与渠道 `url`/`extra` 都打成 `***`；
// 保存时原样提交，后端按同下标沿用旧值，因此「只改去重窗口」不会把 token
// 覆盖成星号。新增渠道必须重新填写真实地址。
const ALERT_KINDS = [
  { value: 'generic', label: '通用 Webhook' },
  { value: 'telegram', label: 'Telegram' },
  { value: 'discord', label: 'Discord' },
  { value: 'bark', label: 'Bark' },
  { value: 'gotify', label: 'Gotify' },
  { value: 'ntfy', label: 'ntfy' },
  { value: 'email', label: '邮件' },
  { value: 'wxpusher', label: 'WxPusher' },
]
interface AlertChannelForm {
  kind: string
  url: string
  extra: string
}
const alertForm = ref({
  webhook: '',
  minInterval: 300,
  notifyOn: '',
  channels: [] as AlertChannelForm[],
})
let alertFormReady = false
function syncAlertForm(force = false): void {
  if (alertFormReady && !force) return
  const a = section('alert')
  const raw = Array.isArray(a.channels) ? (a.channels as unknown[]) : []
  alertForm.value = {
    webhook: typeof a.webhook === 'string' ? a.webhook : '',
    minInterval: typeof a.min_interval === 'number' ? a.min_interval : 300,
    notifyOn: Array.isArray(a.notify_on) ? (a.notify_on as string[]).join(', ') : '',
    channels: raw.map((c) => {
      const o = obj(c)
      return {
        kind: typeof o.kind === 'string' && o.kind ? o.kind : 'generic',
        url: typeof o.url === 'string' ? o.url : '',
        extra: typeof o.extra === 'string' ? o.extra : '',
      }
    }),
  }
  alertFormReady = true
}
function addAlertChannel(): void {
  alertForm.value.channels.push({ kind: 'generic', url: '', extra: '' })
}
function removeAlertChannel(i: number): void {
  alertForm.value.channels.splice(i, 1)
}
const alertSaving = ref(false)
async function saveAlertForm(): Promise<void> {
  alertSaving.value = true
  try {
    const r = await api.alertUpdate({
      webhook: alertForm.value.webhook,
      min_interval: Math.max(0, Math.trunc(Number(alertForm.value.minInterval) || 0)),
      notify_on: alertForm.value.notifyOn
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean),
      channels: alertForm.value.channels.map((c) => ({
        kind: c.kind,
        url: c.url.trim(),
        extra: c.extra.trim(),
      })),
    })
    ui.ok(`告警配置已保存，${r.channels} 个渠道生效`)
    await store.refreshConfig()
    await loadAlert()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    alertSaving.value = false
  }
}

// ---------------------------------------------------------------- 代理三腿
//
// 四条腿（api / cdn / browse / upload）走不同出口：cdn 是录制数据面，挂了
// 表现是「所有房间同时断流」，但房间列表上看不出原因；upload 只管封面与
// 成品上传。概览页要能一眼看到哪条腿在降级，并能当场点一次真实探测。
const proxy = ref<ProxyStatus | null>(null)
const proxyBusy = ref('')
const proxyTested = ref<Record<string, ProxyProbeReply>>({})
const LEG_LABELS: Record<string, string> = {
  api: '接口',
  cdn: '数据面',
  browse: '浏览',
  upload: '上传',
}
async function loadProxy(): Promise<void> {
  try {
    proxy.value = await api.proxyStatus()
  } catch {
    proxy.value = null
  }
}
function legLabel(leg: string): string {
  return LEG_LABELS[leg] ?? leg
}
/** 探测失败原因的中文名（后端给的是 `dns`/`timeout` 这类码）。 */
const FAILURE_LABELS: Record<string, string> = {
  none: '正常',
  invalid_url: '地址非法',
  auth_required: '需要认证',
  connect_refused: '连接被拒',
  timeout: '超时',
  dns: 'DNS 解析失败',
  tls: 'TLS 握手失败',
  transport: '传输中断',
}
function failureLabel(code: string): string {
  return FAILURE_LABELS[code] ?? code
}
async function testLeg(leg: string): Promise<void> {
  proxyBusy.value = leg
  try {
    const r = await api.proxyTest(leg)
    proxyTested.value = { ...proxyTested.value, [leg]: r }
    if (r.ok) {
      const loc = r.exit_loc ? ` · 出口 ${r.exit_loc}` : ''
      ui.ok(`${legLabel(leg)} 通 · ${r.latency_ms}ms${loc}`)
    } else {
      ui.err(`${legLabel(leg)} 不通：${r.hint || r.failure}`)
    }
    await loadProxy()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    proxyBusy.value = ''
  }
}
const proxyBad = computed(() => (proxy.value?.degraded_total ?? 0) > 0)
const proxyCls = computed(() => (proxyBad.value ? 'text-amber-600' : 'text-green-600'))
const FALLBACK_LABELS: Record<string, string> = { direct: '直连兜底', fail: '直接报错' }
const proxySub = computed(() => {
  const p = proxy.value
  if (!p) return '读取中…'
  const direct = p.legs.filter((l) => l.direct).length
  const deg = p.degraded_total ? ` · 降级 ${p.degraded_total}` : ''
  const bk = p.backups ? ` · 备份 ${p.backups}` : ''
  const fb = FALLBACK_LABELS[p.fallback] ?? p.fallback
  return `${p.legs.length} 条腿 · ${direct} 直连${bk}${deg} · ${fb}`
})

const proc = computed(() => store.load?.process ?? null)
const procRows = computed(() => {
  const p = proc.value
  if (!p) return []
  const pct = (v: number) => Math.min(100, Math.max(0, v))
  const bar = (v: number) => (v > 85 ? 'bg-red-500' : v > 60 ? 'bg-amber-500' : 'bg-blue-500')
  return [
    { k: '主进程 CPU', v: `${p.main_cpu.toFixed(1)}%`, w: `${pct(p.main_cpu)}%`, bar: bar(p.main_cpu)},
    { k: '主进程内存', v: fmtBytes(p.main_memory), w: `${pct((p.main_memory / Math.max(1, store.load?.mem_total ?? 1)) * 100)}%`, bar: 'bg-indigo-500'},
    { k: 'ffmpeg CPU', v: `${p.ffmpeg_cpu.toFixed(1)}%`, w: `${pct(p.ffmpeg_cpu)}%`, bar: bar(p.ffmpeg_cpu)},
    { k: 'ffmpeg 内存', v: fmtBytes(p.ffmpeg_memory), w: `${pct((p.ffmpeg_memory / Math.max(1, store.load?.mem_total ?? 1)) * 100)}%`, bar: 'bg-violet-500'},
  ]
})
function fmtDur(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000))
  const h = Math.floor(total / 3600)
  const m = Math.floor((total % 3600) / 60)
  const sec = total % 60
  const p = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${p(m)}:${p(sec)}` : `${m}:${p(sec)}`
}
function fmtUptime(ms: number): string {
  const s = Math.floor(ms / 1000)
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d > 0) return `${d} 天 ${h} 小时`
  if (h > 0) return `${h} 小时 ${m} 分`
  return `${m} 分`
}
async function refreshInfo(): Promise<void> {
  try {
    info.value = await api.info()
  } catch {
    info.value = null
  }
}

// ---------------------------------------------------------------- 鉴权

const password = ref('')
/** 明文显示访问密码。 */
const showPassword = ref(false)
const authBusy = ref(false)
async function login(): Promise<void> {
  if (!password.value) {
    ui.warn('请输入密码')
    return
  }
  authBusy.value = true
  try {
    const st = await api.authStatus()
    // 还没设过密码（无论 enabled 与否）→ 走 setup 设密码即启用；否则正常登录。
    if (!st.has_password) {
      await api.authSetup(password.value)
      await api.authLogin(password.value)
      ui.ok('密码已设置并登录')
    } else {
      await api.authLogin(password.value)
      ui.ok('已登录')
    }
    password.value = ''
    resetAuthCache()
    await refreshInfo()
    await store.refreshAll()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    authBusy.value = false
  }
}
async function logout(): Promise<void> {
  try {
    await api.authLogout()
    resetAuthCache()
    ui.ok('已登出')
    await refreshInfo()
  } catch (e) {
    ui.err(describeError(e))
  }
}

// ---------------------------------------------------------------- 系统信息
let sysTimer: ReturnType<typeof setInterval> | null = null
let cacheTimer: ReturnType<typeof setInterval> | null = null
onMounted(async () => {
  syncAlertForm()
  await refreshInfo()
  await Promise.all([
    loadCache(),
    loadCovers(),
    loadAlert(),
    loadProxy(),
    // 能力矩阵只在 `/api/platforms`；SSE 首帧里那份是空投影，不能指望它。
    store.refreshPlatforms().catch(() => {}),
    store.refreshSystem().catch(() => {}),
  ])
  // 平台列表到手后再拉会员登录平台的实时登录态（三态徽章）。
  void loadLoginStates()
  sysTimer = setInterval(() => {
    void store.refreshSystem().catch(() => {})
  }, 5000)
  cacheTimer = setInterval(() => {
    void loadCache()
  }, 15000)
})
onBeforeUnmount(() => {
  if (sysTimer) clearInterval(sysTimer)
  if (cacheTimer) clearInterval(cacheTimer)
})

// ---------------------------------------------------------------- 分区导航

// ---------------------------------------------------------------- 域 Profile

const profiles = computed<Record<string, Record<string, unknown>>>(() =>
  Object.fromEntries(Object.entries(obj(settings.value.profiles)).map(([id, v]) => [id, obj(v)])),
)
const profileIds = computed(() => Object.keys(profiles.value).sort())
const selectedProfile = ref('')
const activeProfile = computed(() => {
  const id = selectedProfile.value && profiles.value[selectedProfile.value] ? selectedProfile.value : profileIds.value[0]
  return id ?? ''
})
const currentProfile = computed(() => (activeProfile.value ? profiles.value[activeProfile.value] ?? {} : {}))

/**
 * 取 profile 的某个分组；`group` 传空串表示 **profile 顶层**。
 *
 * `kind` / `storage_root` / `poll_base_sec` / `pipeline_ref` 都直接挂在
 * `ProfileConfig` 顶层，不属于任何分组。原先不特判空串，`profile['']` 恒为
 * `undefined`，于是「站点类型」不论配置里是什么都显示「常规域」——看起来像
 * 「只能选常规」。存储位置不在此页配置（见「落盘归档」的 staging/archive）。
 */
function psub(group: string): Record<string, unknown> {
  if (!group) return currentProfile.value
  return obj(currentProfile.value[group])
}
function pstr(group: string, key: string): string {
  const v = psub(group)[key]
  return typeof v === 'string' ? v : ''
}
function pnum(group: string, key: string, fallback = 0): number {
  const v = psub(group)[key]
  return typeof v === 'number' ? v : fallback
}
/** 布尔字段：`Option<bool>` 未写时按域类型默认（成人域开启）。 */
function pflag(group: string, key: string, fallback = false): boolean {
  const v = psub(group)[key]
  return typeof v === 'boolean' ? v : fallback
}
/** 字节字段按 GB 展示（`disk_watermark.reserve_bytes`）。 */
function pgb(group: string, key: string): number {
  const v = psub(group)[key]
  return typeof v === 'number' ? Math.round(v / 1024 ** 3) : 0
}
async function commitBytesGb(field: string, raw: string | undefined): Promise<void> {
  if (raw === undefined) return
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) {
    ui.warn('请输入非负整数')
    return
  }
  try {
    await store.updateField(field, Math.trunc(n * 1024 ** 3))
    delete pdrafts.value[field]
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}
function pf(name: string): string {
  return `profiles.${activeProfile.value}.${name}`
}

const pdrafts = ref<Record<string, string>>({})
function pdraft(field: string, value: string | number): string {
  return pdrafts.value[field] ?? String(value)
}
function setPdraft(field: string, value: string): void {
  pdrafts.value[field] = value
}
async function commitProfile(field: string, raw: string | undefined, kind: 'str' | 'num'): Promise<void> {
  if (raw === undefined) return
  let value: string | number
  if (kind === 'num') {
    const n = Number(raw)
    if (!Number.isFinite(n) || n < 0) {
      ui.warn('请输入非负整数')
      return
    }
    value = Math.trunc(n)
  } else {
    value = raw.trim()
  }
  try {
    await store.updateField(field, value)
    delete pdrafts.value[field]
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}
async function setProfileField(field: string, v: unknown): Promise<void> {
  try {
    await store.updateField(field, v)
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}

const kindOptions = [
  { value: 'fsw', label: '常规域' },
  { value: 'nsfw', label: '成人域' },
]
/**
 * 通用页的站点类型。
 *
 * `kind` 直接挂在 profile 顶层，不属于任何分组——原先写成 `pstr('', 'kind')`
 * 会去读 `profile['']`（永远是 undefined），于是不论配置里是什么都显示「常规域」，
 * 看起来就是「只能选常规」。
 */
const profileKind = computed(() => (pstr('', 'kind') === 'nsfw' ? 'nsfw' : 'fsw'))
function pollField(platform: string): string {
  return `profiles.${activeProfile.value}.platform_overrides.${platform}.poll_base_sec`
}
function pollValue(platform: string): number {
  const ov = obj(psub('platform_overrides')[platform])
  const v = ov.poll_base_sec
  return typeof v === 'number' ? v : 0
}

/** 平台独立配置里某一项的值；没配 / 配 0 都算「跟随通用」。 */
function overrideNum(platform: string, key: string): number {
  const v = obj(psub('platform_overrides')[platform])[key]
  return typeof v === 'number' ? v : 0
}
function overrideStr(platform: string, key: string): string {
  const v = obj(psub('platform_overrides')[platform])[key]
  return typeof v === 'string' ? v : ''
}
function inflightField(platform: string): string {
  return `profiles.${activeProfile.value}.platform_overrides.${platform}.probe_max_inflight`
}
function inflightValue(platform: string): number {
  return overrideNum(platform, 'probe_max_inflight')
}
function intervalField(platform: string): string {
  return `profiles.${activeProfile.value}.platform_overrides.${platform}.probe_min_interval_ms`
}
function intervalValue(platform: string): number {
  return overrideNum(platform, 'probe_min_interval_ms')
}
/**
 * 平台配置页内的标签：空串 = 「通用」，否则是平台 id。
 *
 * 用页内标签而不是左侧导航条目：左侧已有 15 个条目，平台一多会把它撑爆；
 * 而「通用 + 平台」是同一份 profile 的不同覆盖层，切换越近越顺手。
 */
const profileTab = ref('')

/**
 * 页内标签页的平台顺序。
 *
 * 排除 `generic`：通用直链没有平台侧的加密 / 签名 / 鉴权可配，它那一页的
 * 六项覆盖（代理三腿、轮询、探测并发/间隔）与「通用」页完全重合，
 * 单独开一页只会让人以为「通用直链还有额外配置」。
 *
 * 其余平台按 `PROFILE_TAB_ORDER` 排，未列出的追加在后面——新加平台不用
 * 回来改这里，同时也不至于把鲍鱼挤到抖音前面。
 */
const PROFILE_TAB_ORDER = ['douyin', 'stripchat', 'baoyu']
const profileTabs = computed(() =>
  platformList.value
    .filter((p) => p.id !== 'generic')
    .slice()
    .sort((a, b) => {
      const ia = PROFILE_TAB_ORDER.indexOf(a.id)
      const ib = PROFILE_TAB_ORDER.indexOf(b.id)
      return (ia < 0 ? 99 : ia) - (ib < 0 ? 99 : ib)
    }),
)

/** 该平台独立配置了几项（0 = 全部跟随通用）。 */
/** 平台覆盖的**非数值**字段（目前只有 `kind`）提交入口。 */
async function setOverride(platform: string, key: string, value: string): Promise<void> {
  await store.updateField(`profiles.${activeProfile.value}.platform_overrides.${platform}.${key}`, value)
}

function overrideCount(platform: string): number {
  let n = 0
  if (overrideStr(platform, 'kind')) n += 1
  if (pollValue(platform) > 0) n += 1
  if (inflightValue(platform) > 0) n += 1
  if (intervalValue(platform) > 0) n += 1
  return n
}
/**
 * 把该平台的全部独立配置清空（回到「跟随通用」）。
 *
 * 逐字段串行提交：`PUT /api/config` 用单一版本号做乐观锁，并发提交必然
 * 有一半撞 409。清空按「先写空再写 0」统一走同一个值语义。
 */
async function clearOverride(platform: string): Promise<void> {
  await store.updateField(`profiles.${activeProfile.value}.platform_overrides.${platform}.kind`, '')
  await store.updateField(pollField(platform), 0)
  await store.updateField(inflightField(platform), 0)
  await store.updateField(intervalField(platform), 0)
  ui.ok(`已把 ${platformName.value(platform)} 恢复为跟随通用配置`)
}
const platformName = computed(() => {
  const map = new Map<string, string>()
  for (const p of store.platforms) map.set(p.id, p.name || p.id)
  return (id: string) => map.get(id) ?? id
})
const profileBadge = computed(() => {
  const k = pstr('', 'kind') || 'fsw'
  return k === 'nsfw'
    ? { text: '成人域', cls: 'bg-rose-50 text-rose-600' }
    : { text: '常规域', cls: 'bg-emerald-50 text-emerald-600' }
})

interface Sec {
  id: string
  label: string
}
/** 导航一级分组；组内 `items` 是二级条目（对应一张/一组卡片）。
    分组顺序对齐《rust-architecture》§12.5 的 IA：概览 → 平台 → 取流 →
    落盘 → 后处理 → 运维 → 网络，与旧版 SystemView 的 7 组同构。 */
interface SecGroup {
  id: string
  label: string
  items: Sec[]
}
/**
 * 分区顺序 = 数据流的实际走向：先看整体，再接平台（怎么连），
 * 然后解出明文流（每个平台各不相同，最核心），再存到本地，
 * 最后才是搬运 / 加工 / 全局设置。
 *
 * 「平台解密」独立成一层而不是并进「取流协议」：HLS 分片调度、
 * FLV GOP 切段这些是**共用的下游引擎**，而每个平台拿到明文流的
 * 方式（抖音 a_bogus 签名、Stripchat MOUFLON 私有加密、鲍鱼会员
 * Token）完全不同。混在一起会让人以为「协议通道」里的参数对所有
 * 平台一视同仁。
 */
const groups = computed<SecGroup[]>(() => [
  {
    id: 'overview',
    label: '概览',
    items: [
      { id: 'overview', label: '运行概览' },
      { id: 'topology', label: '运行拓扑' },
    ],
  },
  {
    id: 'platform',
    label: '平台接入',
    items: [{ id: 'platform', label: '平台列表' }],
  },
  {
    id: 'decrypt',
    label: '平台解密',
    items: [
      { id: 'decrypt', label: '直播平台解密' },
      { id: 'agora', label: 'Agora 平台解密' },
    ],
  },
  {
    id: 'stream',
    label: '录制参数',
    items: [
      // 先全局、再按协议分类：全局参数是所有协议共用的录制节奏，
      // 各协议只放自己独有的引擎参数（HLS 分片调度 / FLV 自动探测）。
      { id: 'record', label: '全局参数' },
      { id: 'pull', label: '拉流参数' },
    ],
  },
  {
    id: 'archive',
    label: '切分与归档',
    items: [{ id: 'storage', label: '切分归档' }],
  },
  {
    id: 'pipeline',
    label: '后处理管道',
    items: [
      // 通用 worker 配置与具体处理项分开：前者所有节点共用（并发/队列），
      // 后者是 `pipeline.stages` 里逐项启停。
      { id: 'queue', label: '队列' },
      { id: 'pipeline', label: '管道' },
    ],
  },
  {
    id: 'system',
    label: '系统与运维',
    items: [
      { id: 'network', label: '网络代理' },
      { id: 'alert', label: '告警渠道' },
      { id: 'auth', label: '用户与鉴权' },
      { id: 'observe', label: '指标导出' },
    ],
  },
])
const sec = ref('overview')
function goSection(id: string): void {
  sec.value = id
  if (id === 'alert') syncAlertForm()
  window.scrollTo({ top: 0, behavior: 'smooth' })
}

/**
 * 「管道」页的处理项来自 `config.yml` 的 `pipeline.stages`。
 *
 * 顺序就是后端 `from_config` 生成节点的顺序。启停写 `stages[i].enabled`；
 * 节点参数写 `stages[i].options.<key>`，只暴露内建节点真正消费的四个键
 * （`at_sec` / `codec` / `bitrate` / `keep_original`）。
 */
interface PipelineStageView {
  name: string
  enabled: boolean
  options: Record<string, unknown>
}
const pipelineStages = computed<PipelineStageView[]>(() => {
  const raw = section('pipeline').stages
  if (!Array.isArray(raw)) return []
  return raw.map((s) => {
    const o = obj(s)
    const opts = o.options && typeof o.options === 'object' ? (o.options as Record<string, unknown>) : {}
    return {
      name: typeof o.name === 'string' ? o.name : '',
      enabled: o.enabled === true,
      options: opts,
    }
  })
})

const AUDIO_CODECS = [
  { value: 'aac', label: 'AAC（默认）' },
  { value: 'libmp3lame', label: 'MP3' },
]

const pipelineLabels: Record<string, string> = {
  gen_srt: '生成时间字幕',
  extract_cover: '抽取封面',
  emby_metadata: 'Emby 元数据',
  audio_convert: '音频转码',
}
function stageLabel(name: string): string {
  return pipelineLabels[name] ?? (name || '未命名')
}
function toggleStage(i: number, v: boolean): void {
  void setField(`pipeline.stages[${i}].enabled`, v)
}
/** 阶段参数读值：数字型返回 number | ''，字符串型返回 string。 */
function optNum(s: PipelineStageView, key: string): number | '' {
  const v = s.options[key]
  return typeof v === 'number' ? v : ''
}
function optStr(s: PipelineStageView, key: string): string {
  const v = s.options[key]
  return typeof v === 'string' ? v : ''
}
function optBool(s: PipelineStageView, key: string): boolean {
  return s.options[key] === true
}
function setStageOption(i: number, key: string, value: unknown): void {
  void setField(`pipeline.stages[${i}].options.${key}`, value)
}
function setStageNum(i: number, key: string, ev: Event): void {
  const raw = (ev.target as HTMLInputElement).value.trim()
  if (!raw) return
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) {
    ui.warn('请输入非负数字')
    return
  }
  setStageOption(i, key, n)
}
function setStageStr(i: number, key: string, ev: Event): void {
  const raw = (ev.target as HTMLInputElement).value.trim()
  if (!raw) return
  setStageOption(i, key, raw)
}

const proxyLegs = ['api', 'cdn', 'browse', 'upload'] as const

function proxyOf(key: string): string {
  const p = section('net').proxies
  const o = p && typeof p === 'object' ? (p as Record<string, unknown>) : {}
  const v = o[key]
  return typeof v === 'string' ? v : ''
}

/**
 * 是否展开分腿配置。
 *
 * 默认收起的判据是「三条腿当前值完全相同（含全空）」：绝大多数部署只有
 * 一个出口（本机家宽或一个机场节点），三腿各配一个是少数场景（接口走住宅
 * 代理、分片走大带宽机房）。但分腿能力不能删——
 * `docs/3-专题/22-代理与网络穿透.md` 的红线就是三腿可各走各的。
 *
 * 用户手动展开后保持展开（`proxySplit` 一旦为 true 就不再被自动收回）：
 * 自动收起会在他正编辑第二条腿时把界面折叠掉。
 */
const proxyOpen = ref(false)

/** Agora 音频策略：`copy` 零转码直拷 Opus，`aac` 转 AAC 128k（兼容性更好但吃 CPU）。 */
const audioModes = [
  { value: 'copy', label: '直接拷贝（零转码）' },
  { value: 'aac', label: '转 AAC 128k' },
]

/** 半糖签名自检：进行态与最近一次结果摘要（**不回显 token 本体**）。 */
const signTesting = ref(false)
const signTestResult = ref('')

/**
 * 现场签发一次半糖 token，验证 `agora.identity_file` + kiwi 链路是否可用。
 *
 * 用固定测试频道：签名只验证「身份 → 8003 引导 → 9875 签发」这条链路，
 * 与真实房间无关；换成真频道反而会被误以为是房间探测。
 */
async function runAgoraSignTest(): Promise<void> {
  if (signTesting.value) return
  signTesting.value = true
  signTestResult.value = ''
  try {
    // 空频道 = 后端取半糖在线列表第一个房间的真实频道（含 real_room_id 解析）
    const r = await api.agoraSignTest('')
    signTestResult.value =
      `ok · channel=${r.channel} uid=${r.uid} app_id=${r.app_id} ` +
      `token=${r.token_prefix}…(${r.token_len}B) · ${r.elapsed_ms}ms`
    ui.toast('半糖签名成功', 'ok')
  } catch (e) {
    signTestResult.value = describeError(e)
    ui.toast(describeError(e), 'err')
  } finally {
    signTesting.value = false
  }
}

/** 兜底策略选项（`direct` = 代理全灭直连，`fail` = 报错）。 */
const fallbackModes = [
  { value: 'direct', label: '直连兜底' },
  { value: 'fail', label: '直接报错' },
]

/** 共用出口的草稿值（取 api 腿当前值作为代表）。 */
function sharedProxy(): string {
  return proxyOf('api')
}

/**
 * 一次写三条腿。
 *
 * 逐条 `await` 而不是 `Promise.all`：`store.updateField` 用单一
 * `configVersion` 乐观锁，并发三个请求会拿到同一个版本号，后两个必然 409。
 * 串行时每次 `updateField` 内部都会 `refreshConfig()` 推进版本号，第二个
 * 请求才能拿到新号。代价是三次往返，但这是改配置不是热路径。
 */
async function setSharedProxy(v: string): Promise<void> {
  for (const leg of proxyLegs) {
    await store.updateField(`net.proxies.${leg}`, v)
  }
}

</script>

<template>
  <div class="flex gap-4" style="height: calc(100vh - 150px)">
    <!-- 左侧分区导航 -->
    <aside class="w-44 shrink-0 bg-white border border-slate-200 rounded-xl shadow-sm p-2 h-full overflow-auto">
      <div class="text-xs text-slate-500 px-3 py-2 font-medium">配置中心</div>
      <template v-for="g in groups" :key="g.id">
        <div class="text-[10px] font-semibold uppercase tracking-[0.08em] text-slate-400 px-3 pt-2 pb-1">
          {{ g.label }}
        </div>
        <button
          v-for="it in g.items"
          :key="it.id"
          type="button"
          class="w-full text-left px-3 py-2 rounded-lg text-sm transition-colors mb-0.5"
          :class="sec === it.id ? 'bg-blue-50 text-blue-600 font-medium' : 'text-slate-600 hover:bg-slate-50'"
          @click="goSection(it.id)"
        >
          {{ it.label }}
        </button>
      </template>
    </aside>

    <!-- 右侧内容 -->
    <div class="flex-1 min-w-0 flex flex-col h-full">
      <!-- 顶部状态条 -->
      <div
        class="bg-white border border-slate-200 rounded-xl shadow-sm px-4 py-2.5 mb-3 flex items-center justify-between shrink-0 max-w-5xl mx-auto w-full"
      >
        <div class="flex items-center gap-2">
          <span class="text-sm font-medium text-slate-700">系统配置</span>
          <span v-if="dirty.size" class="text-xs text-amber-600 bg-amber-50 px-2 py-0.5 rounded-full">
            有 {{ dirty.size }} 处未提交改动
          </span>
          <span v-else class="text-xs text-slate-500">已同步</span>
        </div>
        <button
          @click="saveAll"
          :disabled="saving"
          class="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700 disabled:opacity-50"
        >
          {{ saving ? '保存中…' : '保存并生效' }}
        </button>
      </div>

      <!-- 滚动区 -->
      <div class="flex-1 overflow-auto pr-1">
        <div class="flex flex-col gap-4 pb-6 max-w-5xl mx-auto w-full">

        <!-- 概览 -->
        <div v-show="sec === 'overview'" data-sec="overview" class="space-y-5">
          <!-- 磁盘水位（staging 为主盘，多个域时全部列出） -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">DISK</span>
              <span class="text-sm font-semibold text-slate-700">磁盘水位</span>
              <span class="text-[11px] text-slate-400">{{ store.disk.length }} 块盘</span>
              <span
                class="ml-auto inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full"
                :class="
                  diskBad
                    ? 'text-red-600 bg-red-50'
                    : diskWarn
                      ? 'text-amber-600 bg-amber-50'
                      : 'text-emerald-600 bg-emerald-50'
                "
              >
                <span
                  class="w-1.5 h-1.5 rounded-full"
                  :class="diskBad ? 'bg-red-500' : diskWarn ? 'bg-amber-500' : 'bg-emerald-500'"
                ></span>
                已用 {{ maxUsedPct.toFixed(1) }}%
              </span>
            </div>

            <div class="px-5 py-4">
            <!-- 总览：三段横向刻度 -->
            <div class="grid grid-cols-3 gap-3 mb-4">
              <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
                <div class="text-[11px] text-slate-500 mb-1">剩余可用</div>
                <div class="text-xl font-semibold tabular-nums tracking-tight" :class="diskCls">
                  {{ freeGB.toFixed(1) }}
                  <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
                </div>
              </div>
              <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
                <div class="text-[11px] text-slate-500 mb-1">已用</div>
                <div class="text-xl font-semibold tabular-nums tracking-tight text-slate-700">
                  {{ usedGB.toFixed(1) }}
                  <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
                </div>
              </div>
              <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
                <div class="text-[11px] text-slate-500 mb-1">总容量</div>
                <div class="text-xl font-semibold tabular-nums tracking-tight text-slate-700">
                  {{ totalGB.toFixed(1) }}
                  <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
                </div>
              </div>
            </div>

            <div
              v-if="store.sys?.disk_low"
              class="mb-3 flex items-center gap-1.5 text-[11px] text-red-600 bg-red-50 rounded-lg px-3 py-2"
            >
              <span class="w-1.5 h-1.5 rounded-full bg-red-500 animate-pulse"></span>
              低于阈值，已暂停开新录制
            </div>

            <!-- 逐盘明细 -->
            <div class="flex flex-col gap-1.5">
              <div
                v-for="(d, i) in store.disk"
                :key="i"
                class="rounded-xl border border-slate-100 px-3.5 py-2.5 transition-colors hover:border-slate-200 hover:bg-slate-50/60"
              >
                <div class="flex items-baseline gap-2">
                  <span
                    class="w-1.5 h-1.5 rounded-full shrink-0 translate-y-[-2px]"
                    :class="
                      levelOf(d) === 'stop'
                        ? 'bg-red-500'
                        : levelOf(d) === 'warn'
                          ? 'bg-amber-500'
                          : 'bg-emerald-500'
                    "
                  ></span>
                  <span class="text-[13px] font-medium text-slate-700">{{ roleLabel(d.role) }}</span>
                  <span
                    class="text-[11px] font-mono tabular-nums ml-auto"
                    :class="
                      levelOf(d) === 'stop'
                        ? 'text-red-600 font-semibold'
                        : levelOf(d) === 'warn'
                          ? 'text-amber-600 font-semibold'
                          : 'text-slate-600'
                    "
                  >
                    {{ usedPct(d) }}%
                  </span>
                </div>
                <div class="mt-1.5 flex items-center gap-2">
                  <div class="flex-1 h-1 rounded-full bg-slate-100 overflow-hidden">
                    <div
                      class="h-full rounded-full transition-all duration-500"
                      :class="barCls(d)"
                      :style="{ width: `${Math.min(usedPct(d), 100)}%` }"
                    />
                  </div>
                  <span class="text-[11px] font-mono tabular-nums text-slate-500 shrink-0">
                    {{ fmtBytes(d.free) }} 可用
                  </span>
                  <span class="text-[11px] font-mono tabular-nums text-slate-400 shrink-0">
                    / {{ fmtBytes(d.total) }}
                  </span>
                </div>
                <div v-if="d.error" class="mt-1 text-[11px] text-red-500">{{ d.error }}</div>
              </div>
              <div
                v-if="!store.disk.length"
                class="py-6 text-center text-[11px] text-slate-400"
              >
                暂无磁盘数据
              </div>
            </div>
            </div>
          </div>

          <!-- 运行状态 KPI -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-emerald-600 text-white">STATUS</span>
              <span class="text-sm font-semibold text-slate-700">运行状态</span>
              <span class="ml-auto text-[11px] text-slate-500/90">每 5 秒刷新</span>
            </div>
            <div class="px-5 py-4 grid grid-cols-2 md:grid-cols-4 gap-2.5">
              <component
                :is="k.onClick ? 'button' : 'div'"
                v-for="k in kpis"
                :key="k.k"
                :title="k.hint"
                class="tile p-3.5 pl-4 text-left"
                :class="k.onClick ? 'cursor-pointer active:scale-[0.99]' : ''"
                @click="k.onClick?.()"
              >
                <div class="text-[11px] tracking-wide text-slate-500 mb-1.5">{{ k.k }}</div>
                <div class="text-2xl font-semibold tabular-nums tracking-tight" :class="k.c">{{ k.v }}</div>
                <div v-if="k.sub" class="text-[10px] text-slate-500 mt-0.5 truncate">{{ k.sub }}</div>
              </component>
            </div>
          </div>

          <!-- 进程采样 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">PROCESS</span>
              <span class="text-sm font-semibold text-slate-700">进程采样</span>
              <span class="ml-auto text-[11px] text-slate-500/90">主进程 + 模块 + ffmpeg 分账</span>
            </div>
            <div class="px-5 py-4 grid grid-cols-2 sm:grid-cols-4 gap-2.5">
              <div v-for="p in procRows" :key="p.k" class="tile px-3 py-2 pl-4">
                <div class="text-[11px] text-slate-500">{{ p.k }}</div>
                <div class="text-sm font-semibold font-mono text-slate-800 mt-0.5">{{ p.v }}</div>
                <div class="h-1 rounded-full bg-slate-100 overflow-hidden mt-1.5">
                  <div class="h-full rounded-full transition-all" :class="p.bar" :style="{ width: p.w }" />
                </div>
              </div>
            </div>
          </div>

          <!-- 录制累计 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-blue-600 text-white">STATS</span>
              <span class="text-sm font-semibold text-slate-700">录制累计</span>
              <span class="ml-auto text-[11px] text-slate-500/90">累计统计</span>
            </div>
            <div class="px-5 py-4 grid grid-cols-2 sm:grid-cols-4 gap-2.5">
              <div
                v-for="k in recKpis"
                :key="k.k"
                class="tile p-3 pl-4"
              >
                <div class="text-[11px] tracking-wide text-slate-500 mb-1">{{ k.k }}</div>
                <div class="text-xl font-semibold tabular-nums tracking-tight" :class="k.c">{{ k.v }}</div>
              </div>
            </div>
          </div>

          <!-- 告警与出口：24h 无人值守的两个静默失败点 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-amber-600 text-white">ALERT</span>
              <span class="text-sm font-semibold text-slate-700">告警与出口</span>
              <span class="ml-auto text-[11px] tabular-nums" :class="proxyCls">{{ proxySub }}</span>
            </div>

            <div class="px-5 py-4">
            <!-- 告警渠道 -->
            <div class="rounded-xl border border-slate-200/70 bg-slate-50/40 px-3.5 py-3">
              <div class="flex items-center gap-2.5">
                <span
                  class="w-1.5 h-1.5 rounded-full shrink-0"
                  :class="alertConfigured ? 'bg-emerald-500' : 'bg-red-500 animate-pulse'"
                ></span>
                <span class="text-[13px] font-semibold text-slate-700">告警渠道</span>
                <span class="text-[11px] tabular-nums" :class="alertCls">{{ alertSub }}</span>
                <button
                  class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
                  :disabled="alertBusy || !alert?.channels"
                  @click="testAlert"
                >
                  {{ alertBusy ? '发送中…' : '发送测试' }}
                </button>
              </div>
              <div v-if="!alertConfigured" class="mt-2 text-[11px] text-red-600 bg-red-50 rounded-lg px-2 py-1.5">
                未配置任何告警渠道，录制异常只会进通知中心、不会推送到手机。
              </div>
              <div v-if="alert?.list.length" class="mt-2 flex items-center gap-1.5 flex-wrap">
                <span
                  v-for="c in alert.list"
                  :key="c.label"
                  class="text-[10px] px-1.5 py-[1px] rounded-full font-medium"
                  :class="alertTested[c.label]
                    ? (alertTested[c.label].ok ? 'bg-emerald-50 text-emerald-600' : 'bg-red-50 text-red-600')
                    : 'bg-slate-100 text-slate-600'"
                  :title="alertTested[c.label]?.error ?? c.label"
                >
                  {{ c.kind }}{{ alertTested[c.label] ? (alertTested[c.label].ok ? ' ✓' : ' ✗') : '' }}
                </span>
                <span class="text-[10px] text-slate-400">去重窗口 {{ Math.round((alert.min_interval_ms ?? 0) / 1000) }}s</span>
              </div>
            </div>

            <!-- 代理三腿 -->
            <div class="mt-2 flex flex-col gap-2">
              <div
                v-for="l in proxy?.legs ?? []"
                :key="l.leg"
                class="rounded-xl border border-slate-200/70 bg-slate-50/40 px-3.5 py-2.5"
              >
                <div class="flex items-center gap-2.5">
                  <span
                    class="w-1.5 h-1.5 rounded-full shrink-0"
                    :class="proxyTested[l.leg]
                      ? (proxyTested[l.leg].ok ? 'bg-emerald-500' : 'bg-red-500')
                      : l.degraded ? 'bg-amber-500' : 'bg-slate-300'"
                  ></span>
                  <span class="text-[13px] font-semibold text-slate-700">{{ legLabel(l.leg) }}</span>
                  <span class="text-[11px] font-mono text-slate-400/90">{{ l.leg }}</span>
                  <span class="text-[11px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-600">
                    {{ l.direct ? '直连' : '代理' }}
                  </span>
                  <span v-if="!l.direct" class="text-[11px] font-mono text-slate-500 truncate max-w-[220px]">{{ l.endpoint }}</span>
                  <span v-if="l.degraded" class="text-[11px] text-amber-600 tabular-nums">降级 {{ l.degraded }}</span>
                  <span
                    v-if="proxyTested[l.leg]"
                    class="text-[11px] tabular-nums"
                    :class="proxyTested[l.leg].ok ? 'text-emerald-600' : 'text-red-600'"
                  >
                    {{ proxyTested[l.leg].ok ? `${proxyTested[l.leg].latency_ms}ms` : failureLabel(proxyTested[l.leg].failure) }}
                    <template v-if="proxyTested[l.leg].exit_loc"> · {{ proxyTested[l.leg].exit_loc }}</template>
                  </span>
                  <button
                    class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
                    :disabled="proxyBusy === l.leg"
                    @click="testLeg(l.leg)"
                  >
                    {{ proxyBusy === l.leg ? '探测中…' : '探测' }}
                  </button>
                </div>
                <div v-if="proxyTested[l.leg] && !proxyTested[l.leg].ok" class="text-[11px] text-red-500 mt-1.5">
                  {{ proxyTested[l.leg].hint }}
                </div>
              </div>
              <div v-if="!proxy" class="text-xs text-slate-400 py-1">暂无代理状态</div>
            </div>
            </div>
          </div>

        </div>

        <!-- 运行拓扑：L1–L5 主链路 + Infra 横切面 -->
        <div v-show="sec === 'topology'" data-sec="topology" class="space-y-5">
          <RuntimeTopology />
        </div>

        <!-- 全局参数（所有协议共用） -->
        <div v-show="sec === 'record'" data-sec="record" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">GLOBAL</span>
            <span class="text-sm font-semibold text-slate-700">全局参数</span>
            <span class="ml-auto text-[11px] text-slate-400">取流节奏 / 并发 / 重试，对所有协议生效</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="探测间隔（秒）">
              <input class="cfgnum" type="number" min="10" :value="draft('recorder.interval', num('recorder', 'interval', 20))"
                @input="setDraft('recorder.interval', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="全局并发录制上限">
              <input class="cfgnum" type="number" min="1" :value="draft('recorder.max_concurrent', num('recorder', 'max_concurrent', 4))"
                @input="setDraft('recorder.max_concurrent', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="最短有效时长（秒）">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.min_valid_duration', num('recorder', 'min_valid_duration'))"
                @input="setDraft('recorder.min_valid_duration', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="停滞判定（秒）">
              <input class="cfgnum" type="number" min="5" :value="draft('recorder.stall_timeout', num('recorder', 'stall_timeout', 45))"
                @input="setDraft('recorder.stall_timeout', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="CDN 故障加速倍数">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.stall_err_divisor', num('recorder', 'stall_err_divisor', 3))"
                @input="setDraft('recorder.stall_err_divisor', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="串行启动闸门（秒）">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.start_gate_seconds', num('recorder', 'start_gate_seconds', 3))"
                @input="setDraft('recorder.start_gate_seconds', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="最小有效体积（MB）">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.min_file_size_mb', num('recorder', 'min_file_size_mb', 1))"
                @input="setDraft('recorder.min_file_size_mb', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="断流重试次数">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.max_retries', num('recorder', 'max_retries'))"
                @input="setDraft('recorder.max_retries', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="仅录制音频">
              <SwToggle :model-value="flag('recorder', 'audio_only')" @update:model-value="(v) => setField('recorder.audio_only', v)" />
            </FieldRow>
          </div>
        </div>

        <!-- 平台解密 · 取流路径 -->
        <div v-show="sec === 'decrypt'" data-sec="decrypt" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-fuchsia-600 text-white">DECRYPT</span>
            <span class="text-sm font-semibold text-slate-700">直播平台解密</span>
          </div>
          <div class="px-5 py-4 flex flex-col gap-5">
            <div v-for="grp in decryptGroups" :key="grp.key">
              <div class="flex items-center gap-2 mb-2.5">
                <span class="w-1.5 h-1.5 rounded-full" :class="grp.dot"></span>
                <span class="text-sm font-semibold text-slate-700">{{ grp.title }}</span>
                <span class="text-xs text-slate-400">{{ grp.items.length }} 个</span>
              </div>
              <div class="flex flex-col gap-2">
                <div
                  v-for="p in grp.items"
                  :key="p.id"
                  class="rounded-xl border border-slate-200/90 bg-white overflow-hidden"
                >
                  <!-- 平台头 -->
                  <div class="px-3.5 py-2.5 flex items-center gap-2 flex-wrap border-b border-slate-100">
                    <div
                      class="h-7 rounded-lg flex items-center justify-center shrink-0 ring-1 ring-white/40"
                      :class="[
                        iconWidth(p.id, 'w-7'),
                        isFullBleed(p.id)
                          ? 'overflow-hidden'
                          : platformIcon(p.id)
                            ? 'bg-white p-0.5'
                            : 'text-white text-[11px] font-bold bg-gradient-to-br',
                        platformIcon(p.id) ? '' : grp.grad,
                      ]"
                    >
                      <img
                        v-if="platformIcon(p.id)"
                        :src="platformIcon(p.id)"
                        alt=""
                        class="w-full h-full"
                        :class="isFullBleed(p.id) ? 'object-cover' : 'object-contain'"
                      />
                      <template v-else>{{ (p.name || p.id).slice(0, 1) }}</template>
                    </div>
                    <span class="text-[13px] font-semibold text-slate-800">{{ p.name || p.id }}</span>
                    <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-600 font-medium">
                      {{ p.form_label || p.form || '未声明' }}
                    </span>
                    <span
                      v-if="p.needs_crypto_module"
                      class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-600 font-medium"
                    >专用解密</span>
                    <span
                      v-else-if="p.needs_webrtc"
                      class="text-[10px] px-1.5 py-[1px] rounded-full bg-violet-50 text-violet-600 font-medium"
                    >RTP 解包</span>
                    <span
                      v-else-if="p.is_hls"
                      class="text-[10px] px-1.5 py-[1px] rounded-full bg-cyan-50 text-cyan-600 font-medium"
                    >标准分片</span>
                    <span
                      v-else
                      class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-50 text-slate-500 font-medium"
                    >直链下载</span>
                    <span class="text-[10px] font-mono text-slate-400">{{ (p.protocols || []).join(' · ') }}</span>
                    <span class="ml-auto text-[10px] text-slate-400 truncate max-w-[220px]" :title="p.reuses">
                      {{ p.reuses || '—' }}
                    </span>
                  </div>
                  <!-- 破解步骤（拓扑链路）；鲍鱼聚合平台按子平台细分 -->
                  <div v-if="p.id === 'baoyu'" class="px-3.5 py-3 flex flex-col gap-2">
                    <div class="flex items-center gap-1.5 text-[10px] text-slate-400">
                      <span class="w-1.5 h-1.5 rounded-full bg-violet-400"></span>
                      聚合平台，按 plat_id 分流到各子平台
                    </div>
                    <div
                      v-for="c in BAOYU_CHILDREN"
                      :key="c.code"
                      class="rounded-lg border border-slate-100 bg-slate-50/40 px-2.5 py-2"
                    >
                      <div class="flex items-center gap-2 flex-wrap">
                        <span class="text-[11px] font-semibold text-slate-700">{{ c.name }}</span>
                        <span class="text-[9px] font-mono px-1 py-[1px] rounded bg-white border border-slate-200 text-slate-400">
                          plat_id {{ c.code }}
                        </span>
                        <span class="text-[10px] text-slate-500">{{ c.route }}</span>
                      </div>
                      <div class="mt-1.5 flex items-stretch overflow-x-auto">
                        <template v-for="(s, i) in c.steps" :key="i">
                          <div class="shrink-0 rounded-md border border-slate-100 bg-white px-2 py-1.5">
                            <div class="flex items-center gap-1.5 min-w-0">
                              <span class="w-3.5 h-3.5 rounded-full text-[8px] font-bold text-white flex items-center justify-center shrink-0 bg-violet-400">
                                {{ i + 1 }}
                              </span>
                              <span class="text-[10px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
                            </div>
                          </div>
                          <div
                            v-if="i < c.steps.length - 1"
                            class="w-4 shrink-0 flex items-center justify-center text-slate-300 text-[10px]"
                          >→</div>
                        </template>
                      </div>
                    </div>
                  </div>
                  <div v-else class="px-3.5 py-3 flex items-stretch overflow-x-auto">
                    <template v-for="(s, i) in crackSteps(p)" :key="i">
                      <div class="shrink-0 rounded-lg border border-slate-100 bg-slate-50/60 px-2.5 py-2">
                        <div class="flex items-center gap-1.5 min-w-0">
                          <span
                            class="w-4 h-4 rounded-full text-[9px] font-bold text-white flex items-center justify-center shrink-0 bg-gradient-to-br"
                            :class="grp.grad"
                          >{{ i + 1 }}</span>
                          <span class="text-[11px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
                        </div>
                      </div>
                      <div
                        v-if="i < crackSteps(p).length - 1"
                        class="w-5 shrink-0 flex items-center justify-center text-slate-300 text-xs"
                      >→</div>
                    </template>
                  </div>
                </div>
              </div>
            </div>

            <div v-if="!decryptGroups.length" class="py-10 text-center text-xs text-slate-400">
              {{ store.platforms.length ? '没有已登记的平台' : '加载中…' }}
            </div>
          </div>
        </div>

        <!-- 拉流参数：HLS / FLV / RTP 三张独立卡片 -->
        <div v-show="sec === 'pull'" data-sec="pull" class="flex flex-col gap-4">
          <!-- HLS 分片 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-cyan-600 text-white">HLS</span>
              <span class="text-sm font-semibold text-slate-700">HLS 分片</span>
              <span class="ml-auto text-[11px] text-slate-400">m3u8 轮询与分片下载</span>
            </div>
            <div class="px-5 py-2">
              <FieldRow label="分片并发数">
                <input class="cfgnum" type="number" min="1" :value="draft('recorder.segment_concurrency', num('recorder', 'segment_concurrency', 4))"
                  @input="setDraft('recorder.segment_concurrency', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="开播档位等待（秒）">
                <input class="cfgnum" type="number" min="0" :value="draft('recorder.quality_wait_secs', num('recorder', 'quality_wait_secs', 15))"
                  @input="setDraft('recorder.quality_wait_secs', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="档位等待重拉间隔（秒）">
                <input class="cfgnum" type="number" min="1" :value="draft('recorder.quality_wait_poll_secs', num('recorder', 'quality_wait_poll_secs', 1))"
                  @input="setDraft('recorder.quality_wait_poll_secs', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="播放列表轮询（毫秒）">
                <input class="cfgnum" type="number" min="200" :value="draft('record.poll_interval_ms', num('record', 'poll_interval_ms', 1200))"
                  @input="setDraft('record.poll_interval_ms', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="写队列上限">
                <input class="cfgnum" type="number" min="16" :value="draft('record.write_queue', num('record', 'write_queue', 256))"
                  @input="setDraft('record.write_queue', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="连续空轮判下播">
                <input class="cfgnum" type="number" min="1" :value="draft('record.empty_round_limit', num('record', 'empty_round_limit', 10))"
                  @input="setDraft('record.empty_round_limit', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="连续失败重建 Session">
                <input class="cfgnum" type="number" min="1" :value="draft('record.pending_limit', num('record', 'pending_limit', 20))"
                  @input="setDraft('record.pending_limit', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="单分片失败跳过阈值">
                <input class="cfgnum" type="number" min="1" :value="draft('record.segment_fail_limit', num('record', 'segment_fail_limit', 5))"
                  @input="setDraft('record.segment_fail_limit', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
            </div>
          </div>

          <!-- DASH：独立解析，分片录制复用 HLS 引擎 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">DASH</span>
              <span class="text-sm font-semibold text-slate-700">DASH / MPD</span>
              <span class="ml-auto text-[11px] text-slate-400">独立解析 MPD，复用分片引擎</span>
            </div>
            <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
              MPD 会展开成与 HLS 同形的分片清单，录制阶段复用上面 HLS 的分片并发、播放列表轮询、写队列与判停阈值；DASH 当前没有独立可调参数。
            </div>
          </div>

          <!-- FLV 直连 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-orange-600 text-white">FLV</span>
              <span class="text-sm font-semibold text-slate-700">FLV 直链</span>
              <span class="ml-auto text-[11px] text-slate-400">原生解析器</span>
            </div>
            <div class="px-5 py-2">
              <FieldRow label="读超时基线（秒）">
                <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.rw_timeout_sec', numPath('recorder.flv.rw_timeout_sec'))"
                  @input="setDraft('recorder.flv.rw_timeout_sec', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="重连退避上限（秒）">
                <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.reconnect_delay_max', numPath('recorder.flv.reconnect_delay_max'))"
                  @input="setDraft('recorder.flv.reconnect_delay_max', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <FieldRow label="单次读缓冲（KB）">
                <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.buf_size_kb', numPath('recorder.flv.buf_size_kb'))"
                  @input="setDraft('recorder.flv.buf_size_kb', ($event.target as HTMLInputElement).value)" />
              </FieldRow>
              <p class="text-[11px] leading-relaxed text-slate-400 pt-2">
                FLV 由原生解析器直连拉流（不是 ffmpeg）。填 0 使用内置默认：读超时 15s、退避上限 5s（收敛 1–30）、读缓冲 64KB（收敛 32–256）。保存后下一轮连接生效。
              </p>
            </div>
          </div>

          <!-- RTMP 直推 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-rose-600 text-white">RTMP</span>
              <span class="text-sm font-semibold text-slate-700">RTMP 直推</span>
              <span class="ml-auto text-[11px] text-slate-400">ffmpeg 协议终结</span>
            </div>
            <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
              RTMP 由 ffmpeg 作为协议终结器（`-c copy` 转封装后交给切分引擎），读超时、重连退避与读缓冲复用上面 FLV 的三项参数（`recorder.flv.*`）；RTMP 当前没有独立可调参数。
            </div>
          </div>

          <!-- RTP 收流 -->
          <div class="card border overflow-hidden">
            <div class="card-head px-5 py-3 flex items-center gap-2">
              <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-teal-600 text-white">RTP</span>
              <span class="text-sm font-semibold text-slate-700">RTP 收流（Agora）</span>
              <span class="ml-auto text-[11px] text-slate-400">Agora WebRTC · 裸 RTP / SRTP</span>
            </div>
            <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
              RTP 收流由接收器按 SDP 自动协商（ICE / DTLS / SRTP 与重排窗口均取内置值），当前没有需要手动调整的协议参数。
            </div>
          </div>
        </div>

        <!-- Agora 分类参数 -->
        <div v-show="sec === 'agora'" data-sec="agora" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-violet-600 text-white">RTC</span>
            <span class="text-sm font-semibold text-slate-700">Agora / WebRTC</span>
            <span class="ml-auto text-[11px] text-slate-400">SRTP 收流与音频处理</span>
          </div>
          <div class="px-5 py-4 flex flex-col gap-3">
            <!-- 收流链路拓扑：Agora 没有房间号概念，不放进 platformList，单独画在这里 -->
            <div class="rounded-xl border border-slate-200/90 bg-white overflow-hidden">
              <div class="px-3.5 py-2.5 flex items-center gap-2 flex-wrap border-b border-slate-100">
                <div class="w-7 h-7 rounded-lg flex items-center justify-center shrink-0 text-white text-[11px] font-bold bg-gradient-to-br from-violet-500 to-fuchsia-500">
                  A
                </div>
                <span class="text-[13px] font-semibold text-slate-800">Agora / 半糖</span>
                <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-violet-50 text-violet-600 font-medium">WebRTC</span>
                <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-600 font-medium">kiwi 签发</span>
                <span class="text-[10px] font-mono text-slate-400">webrtc · srtp</span>
                <span class="ml-auto text-[10px] text-slate-400 truncate max-w-[220px]" title="05-L1 §3.5e.2">
                  05-L1 §3.5e.2
                </span>
              </div>
              <div class="px-3.5 py-3 flex flex-wrap items-stretch gap-y-2">
                <template v-for="(s, i) in WEBRTC_STEPS" :key="i">
                  <!-- 步骤与箭头绑成一个不可拆的单元，换行时箭头不会单独掉到下一行 -->
                  <div class="flex items-center shrink-0">
                    <div class="rounded-lg border border-slate-100 bg-slate-50/60 px-2.5 py-2">
                      <div class="flex items-center gap-1.5 min-w-0">
                        <span class="w-4 h-4 rounded-full text-[9px] font-bold text-white flex items-center justify-center shrink-0 bg-gradient-to-br from-violet-500 to-fuchsia-500">
                          {{ i + 1 }}
                        </span>
                        <span class="text-[11px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
                      </div>
                    </div>
                    <div
                      v-if="i < WEBRTC_STEPS.length - 1"
                      class="w-5 flex items-center justify-center text-slate-300 text-xs"
                    >→</div>
                  </div>
                </template>
              </div>
            </div>

            <!-- 音频编码 -->
            <section v-if="transportList.length" class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-100 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-emerald-500"></span>
                <span class="text-xs font-semibold text-slate-700">音频编码</span>
                <span class="ml-auto text-[10px] font-medium px-2 py-0.5 rounded-full bg-emerald-50 text-emerald-600">
                  推荐 copy · 零转码
                </span>
              </div>
              <div class="px-4">
                <FieldRow label="音频处理">
                  <SelDropdown
                    :model-value="str('agora', 'audio_mode') || 'copy'"
                    :options="audioModes"
                    @update:model-value="(v) => setField('agora.audio_mode', v)"
                  />
                </FieldRow>
              </div>
            </section>

            <!-- 半糖签名自检 -->
            <section v-if="transportList.length" class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-100 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
                <span class="text-xs font-semibold text-slate-700">半糖签名</span>
                <span class="text-[11px] text-slate-400">kiwi · 9875</span>
              </div>
              <div class="px-4 py-3 flex items-center gap-3">
                <span class="text-[11px] leading-snug text-slate-500 flex-1 min-w-0">
                  取半糖在线列表第一个房间，用真实频道现场签发一次 token。
                </span>
                <button
                  type="button"
                  class="shrink-0 px-3 py-1.5 rounded-lg text-xs font-medium border border-slate-300 bg-white text-slate-700 transition-colors hover:border-slate-400 disabled:opacity-50 disabled:cursor-not-allowed"
                  :disabled="signTesting"
                  @click="runAgoraSignTest"
                >
                  {{ signTesting ? '签发中…' : '半糖签名测试' }}
                </button>
              </div>
              <div v-if="signTestResult" class="px-4 pb-3 text-[11px] font-mono leading-snug text-slate-500 break-all">
                {{ signTestResult }}
              </div>
            </section>
          </div>
        </div>

        <!-- 网络与代理 -->
        <div v-show="sec === 'network'" data-sec="network" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">NET</span>
            <span class="text-sm font-semibold text-slate-700">网络与代理</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="浏览器指纹">
              <SelDropdown
                :model-value="str('net', 'browser_profile') || 'chrome'"
                :options="browserProfiles"
                @update:model-value="(v) => setField('net.browser_profile', v)"
              />
            </FieldRow>
            <FieldRow label="出口代理">
              <input
                class="cfgtext"
                placeholder="http://127.0.0.1:7890（留空 = 直连）"
                :value="draft('net.proxies.api', sharedProxy())"
                @input="setDraft('net.proxies.api', ($event.target as HTMLInputElement).value)"
                @blur="setSharedProxy(draft('net.proxies.api', sharedProxy()))"
                @keyup.enter="setSharedProxy(draft('net.proxies.api', sharedProxy()))"
              />
            </FieldRow>
            <FieldRow label="代理全灭时">
              <SelDropdown
                :model-value="str('net', 'proxy_fallback') || 'direct'"
                :options="fallbackModes"
                @update:model-value="(v) => setField('net.proxy_fallback', v)"
              />
            </FieldRow>
            <!-- 分腿 / 认证 / 备份 / ECH / 限流收进弹窗：这些偶尔才动一次，
                 内联展开会把分区撑到两屏，而日常只改上面那个出口地址。 -->
            <div class="flex items-center justify-end py-2.5">
              <button
                type="button"
                class="px-3 py-1.5 rounded-lg border border-slate-200 text-[12px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600"
                @click="proxyOpen = true"
              >
                详细配置
              </button>
            </div>
          </div>
        </div>

        <!-- 平台管理 -->
        <div v-show="sec === 'platform'" data-sec="platform" class="card overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">PLATFORM</span>
            <span class="text-sm font-semibold text-slate-700">平台管理</span>
          </div>
          <div class="px-5 py-4 flex flex-col gap-5">
            <div v-for="grp in platformGroups" :key="grp.key">
              <div class="flex items-center gap-2 mb-2.5">
                <span class="w-1.5 h-1.5 rounded-full" :class="grp.dot"></span>
                <span class="text-sm font-semibold text-slate-700">{{ grp.title }}</span>
                <span class="text-xs text-slate-400">{{ grp.items.length }} 个</span>
              </div>
              <div class="grid grid-cols-2 md:grid-cols-4 gap-2">
                <button
                  v-for="p in grp.items"
                  :key="p.id"
                  type="button"
                  class="group text-left rounded-xl border border-slate-200/90 bg-white px-2.5 py-2 flex items-center gap-2 transition-all hover:border-indigo-300 hover:shadow-[0_6px_20px_-10px_rgba(79,70,229,0.35)] hover:-translate-y-px"
                  @click="openPlatform(p)"
                >
                  <div
                    class="h-8 rounded-[9px] flex items-center justify-center shrink-0"
                    :class="[
                      iconWidth(p.id, 'w-8'),
                      isFullBleed(p.id)
                        ? 'overflow-hidden'
                        : platformIcon(p.id)
                          ? ''
                          : 'ring-1 ring-white/40 text-white text-xs font-bold bg-gradient-to-br shadow-[0_2px_6px_-2px_rgba(15,23,42,0.3)]',
                      platformIcon(p.id) ? '' : grp.grad,
                    ]"
                  >
                    <img
                      v-if="platformIcon(p.id)"
                      :src="platformIcon(p.id)"
                      alt=""
                      class="w-full h-full rounded-[9px]"
                      :class="isFullBleed(p.id) ? 'object-cover' : 'object-contain'"
                    />
                    <template v-else>{{ (p.name || p.id).slice(0, 1) }}</template>
                  </div>
                  <div class="flex-1 min-w-0">
                    <div class="flex items-center gap-1.5 min-w-0">
                      <span
                        class="w-1.5 h-1.5 rounded-full shrink-0"
                        :class="p.enabled ? 'bg-emerald-500 shadow-[0_0_0_2.5px_rgba(16,185,129,0.16)]' : 'bg-slate-300'"
                      ></span>
                      <span class="text-[13px] font-semibold text-slate-800 truncate">{{ p.name || p.id }}</span>
                    </div>
                    <div class="mt-0.5 flex items-center gap-1 flex-wrap">
                      <span
                        v-for="proto in (p.protocols || [])"
                        :key="proto"
                        class="text-[9px] leading-none px-1.5 py-[2px] rounded bg-slate-100 text-slate-500 font-medium tracking-wide uppercase"
                      >{{ proto }}</span>
                    </div>
                    <div class="mt-1 flex items-center gap-1.5 flex-wrap">
                      <span
                        class="text-[10px] px-1.5 py-[1px] rounded-full font-medium"
                        :class="credBadge(p).cls"
                      >
                        {{ credBadge(p).text }}
                      </span>
                      <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-500 font-medium">
                        {{ p.use_proxy ? '走代理' : '直连' }}
                      </span>
                    </div>
                  </div>
                  <span class="text-slate-300 group-hover:text-indigo-400 text-base shrink-0 transition-colors">›</span>
                </button>
              </div>
              <div v-if="!grp.items.length" class="text-xs text-slate-300 py-2 pl-4">（暂无）</div>
            </div>
            <div v-if="!store.platforms.length" class="py-8 text-center text-slate-400 text-sm">加载中…</div>
          </div>
        </div>

        <!-- 平台配置已并入各平台弹窗的「高级设置」，此块保留兼容旧 URL，不再展示。 -->
        <div v-if="false" data-sec="profile" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">PROFILE</span>
            <span class="text-sm font-semibold text-slate-700">平台配置</span>
            <span class="ml-auto text-[10px] px-2 py-0.5 rounded font-medium" :class="profileBadge.cls">{{ profileBadge.text }}</span>
          </div>

          <!-- 标签页：第一个固定是「通用」，后面按平台列表顺序 -->
          <div class="px-4 sm:px-5 pt-3 flex flex-wrap gap-1 border-b border-slate-200/70 pb-2">
            <button
              type="button"
              class="px-3 py-1.5 rounded-lg text-xs font-medium transition-colors"
              :class="
                profileTab === ''
                  ? 'bg-slate-900 text-white'
                  : 'text-slate-600 hover:bg-slate-100'
              "
              @click="profileTab = ''"
            >
              通用
            </button>
            <button
              v-for="p in profileTabs"
              :key="p.id"
              type="button"
              class="px-3 py-1.5 rounded-lg text-xs font-medium transition-colors inline-flex items-center gap-1.5"
              :class="
                profileTab === p.id
                  ? 'bg-slate-900 text-white'
                  : 'text-slate-600 hover:bg-slate-100'
              "
              @click="profileTab = p.id"
            >
              {{ p.name || p.id }}
              <span
                v-if="overrideCount(p.id)"
                class="text-[10px] px-1 rounded"
                :class="profileTab === p.id ? 'bg-white/20 text-white' : 'bg-indigo-50 text-indigo-600'"
              >{{ overrideCount(p.id) }}</span>
            </button>
          </div>

          <!-- 通用页 -->
          <div v-if="activeProfile && profileTab === ''" class="p-4 sm:p-5 space-y-4">
            <section class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-indigo-500"></span>
                <span class="text-xs font-semibold text-slate-700">通用参数</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="站点类型">
                  <SelDropdown
                    :model-value="profileKind"
                    :options="kindOptions"
                    @update:model-value="(v) => setProfileField(pf('kind'), v)"
                  />
                </FieldRow>
                <FieldRow label="轮询间隔（秒）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('poll_base_sec'), pnum('', 'poll_base_sec'))"
                    @input="setPdraft(pf('poll_base_sec'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('poll_base_sec'), pdrafts[pf('poll_base_sec')], 'num')"
                    @keyup.enter="commitProfile(pf('poll_base_sec'), pdrafts[pf('poll_base_sec')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="存储根目录">
                  <input
                    class="cfgnum"
                    type="text"
                    placeholder="留空跟随 output.staging/archive"
                    :value="pdraft(pf('storage_root'), pstr('', 'storage_root'))"
                    @input="setPdraft(pf('storage_root'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('storage_root'), pdrafts[pf('storage_root')], 'str')"
                    @keyup.enter="commitProfile(pf('storage_root'), pdrafts[pf('storage_root')], 'str')"
                  />
                </FieldRow>
                <FieldRow label="后处理管道模板">
                  <input
                    class="cfgnum"
                    type="text"
                    placeholder="留空用默认管道"
                    :value="pdraft(pf('pipeline_ref'), pstr('', 'pipeline_ref'))"
                    @input="setPdraft(pf('pipeline_ref'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('pipeline_ref'), pdrafts[pf('pipeline_ref')], 'str')"
                    @keyup.enter="commitProfile(pf('pipeline_ref'), pdrafts[pf('pipeline_ref')], 'str')"
                  />
                </FieldRow>
              </div>
            </section>

            <section class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
                <span class="text-xs font-semibold text-slate-700">磁盘与留存</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="告警水位（%）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    max="100"
                    :value="pdraft(pf('disk_watermark.warn_pct'), pnum('disk_watermark', 'warn_pct', 15))"
                    @input="setPdraft(pf('disk_watermark.warn_pct'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('disk_watermark.warn_pct'), pdrafts[pf('disk_watermark.warn_pct')], 'num')"
                    @keyup.enter="commitProfile(pf('disk_watermark.warn_pct'), pdrafts[pf('disk_watermark.warn_pct')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="停录水位（%）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    max="100"
                    :value="pdraft(pf('disk_watermark.stop_pct'), pnum('disk_watermark', 'stop_pct', 5))"
                    @input="setPdraft(pf('disk_watermark.stop_pct'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('disk_watermark.stop_pct'), pdrafts[pf('disk_watermark.stop_pct')], 'num')"
                    @keyup.enter="commitProfile(pf('disk_watermark.stop_pct'), pdrafts[pf('disk_watermark.stop_pct')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="硬预留空间（GB）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('disk_watermark.reserve_bytes'), pgb('disk_watermark', 'reserve_bytes'))"
                    @input="setPdraft(pf('disk_watermark.reserve_bytes'), ($event.target as HTMLInputElement).value)"
                    @blur="commitBytesGb(pf('disk_watermark.reserve_bytes'), pdrafts[pf('disk_watermark.reserve_bytes')])"
                    @keyup.enter="commitBytesGb(pf('disk_watermark.reserve_bytes'), pdrafts[pf('disk_watermark.reserve_bytes')])"
                  />
                </FieldRow>
                <FieldRow label="探测并发上限（需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('probe_budget.max_inflight'), pnum('probe_budget', 'max_inflight'))"
                    @input="setPdraft(pf('probe_budget.max_inflight'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('probe_budget.max_inflight'), pdrafts[pf('probe_budget.max_inflight')], 'num')"
                    @keyup.enter="commitProfile(pf('probe_budget.max_inflight'), pdrafts[pf('probe_budget.max_inflight')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="探测最小间隔（毫秒，需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('probe_budget.min_interval_ms'), pnum('probe_budget', 'min_interval_ms'))"
                    @input="setPdraft(pf('probe_budget.min_interval_ms'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('probe_budget.min_interval_ms'), pdrafts[pf('probe_budget.min_interval_ms')], 'num')"
                    @keyup.enter="commitProfile(pf('probe_budget.min_interval_ms'), pdrafts[pf('probe_budget.min_interval_ms')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="最长留存（天）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_retain_days'), pnum('retention', 'max_retain_days'))"
                    @input="setPdraft(pf('retention.max_retain_days'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_retain_days'), pdrafts[pf('retention.max_retain_days')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_retain_days'), pdrafts[pf('retention.max_retain_days')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="域总量上限（GB）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_total_gb'), pnum('retention', 'max_total_gb'))"
                    @input="setPdraft(pf('retention.max_total_gb'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_total_gb'), pdrafts[pf('retention.max_total_gb')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_total_gb'), pdrafts[pf('retention.max_total_gb')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="单主播保留场次">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_items'), pnum('retention', 'max_items'))"
                    @input="setPdraft(pf('retention.max_items'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_items'), pdrafts[pf('retention.max_items')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_items'), pdrafts[pf('retention.max_items')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="优先清理可疑归档">
                  <SwToggle
                    :model-value="pflag('retention', 'delete_suspect_first', true)"
                    @update:model-value="(v) => setProfileField(pf('retention.delete_suspect_first'), v)"
                  />
                </FieldRow>
              </div>
            </section>

            <section class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-rose-500"></span>
                <span class="text-xs font-semibold text-slate-700">敏感内容防护</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="缩略图打码">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'blur_thumbnails', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.blur_thumbnails'), v)"
                  />
                </FieldRow>
                <FieldRow label="跳过敏感帧采样">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'skip_sensitive_frames', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.skip_sensitive_frames'), v)"
                  />
                </FieldRow>
                <FieldRow label="展示原图需二次确认">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'require_confirm', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.require_confirm'), v)"
                  />
                </FieldRow>
                <FieldRow label="打码半径（0 = 默认）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    max="200"
                    :value="pdraft(pf('nsfw_guard.blur_radius'), pnum('nsfw_guard', 'blur_radius'))"
                    @input="setPdraft(pf('nsfw_guard.blur_radius'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('nsfw_guard.blur_radius'), pdrafts[pf('nsfw_guard.blur_radius')], 'num')"
                    @keyup.enter="commitProfile(pf('nsfw_guard.blur_radius'), pdrafts[pf('nsfw_guard.blur_radius')], 'num')"
                  />
                </FieldRow>
                <p class="px-1 pb-2 text-[11px] leading-relaxed text-slate-400">
                  缩略图打码同时作用于 Emby 封面：开启后归档封面按 `blur_radius` 做 boxblur，原图仍需二次确认才能查看。
                </p>
              </div>
            </section>
          </div>

          <!-- 平台页：与「通用页」同一套分组卡片样式，字段仍是本平台可覆盖项 -->
          <div v-if="activeProfile && profileTab" class="p-4 sm:p-5 space-y-4">
            <div class="flex items-center gap-2">
              <span class="text-[11px] text-slate-500">
                {{ overrideCount(profileTab) ? `已独立配置 ${overrideCount(profileTab)} 项，其余跟随通用` : '全部跟随通用配置' }}
              </span>
              <button
                v-if="overrideCount(profileTab)"
                class="ml-auto text-[11px] text-slate-400 hover:text-rose-600"
                @click="clearOverride(profileTab)"
              >恢复通用</button>
            </div>

            <section class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-indigo-500"></span>
                <span class="text-xs font-semibold text-slate-700">通用参数（跟随通用）</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="站点类型">
                  <SelDropdown
                    :model-value="overrideStr(profileTab, 'kind')"
                    :options="[{ value: '', label: '跟随通用' }, ...kindOptions]"
                    @update:model-value="(v: string) => setOverride(profileTab, 'kind', v)"
                  />
                </FieldRow>
                <FieldRow label="轮询间隔（秒）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    placeholder="跟随通用"
                    :value="pdraft(pollField(profileTab), pollValue(profileTab) || '')"
                    @input="setPdraft(pollField(profileTab), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pollField(profileTab), pdrafts[pollField(profileTab)], 'num')"
                    @keyup.enter="commitProfile(pollField(profileTab), pdrafts[pollField(profileTab)], 'num')"
                  />
                </FieldRow>
              </div>
            </section>

            <section class="rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
                <span class="text-xs font-semibold text-slate-700">磁盘与留存（跟随通用）</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="探测并发上限（需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    placeholder="跟随通用"
                    :value="pdraft(inflightField(profileTab), inflightValue(profileTab) || '')"
                    @input="setPdraft(inflightField(profileTab), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(inflightField(profileTab), pdrafts[inflightField(profileTab)], 'num')"
                    @keyup.enter="commitProfile(inflightField(profileTab), pdrafts[inflightField(profileTab)], 'num')"
                  />
                </FieldRow>
                <FieldRow label="探测最小间隔（毫秒，需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    placeholder="跟随通用"
                    :value="pdraft(intervalField(profileTab), intervalValue(profileTab) || '')"
                    @input="setPdraft(intervalField(profileTab), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(intervalField(profileTab), pdrafts[intervalField(profileTab)], 'num')"
                    @keyup.enter="commitProfile(intervalField(profileTab), pdrafts[intervalField(profileTab)], 'num')"
                  />
                </FieldRow>
              </div>
            </section>

            <p class="text-[11px] text-slate-400">
              留空 / 填 0 表示跟随「通用配置」。存储位置由下方「落盘归档」的 staging/archive 统一控制。
            </p>
          </div>
        </div>

        <!-- 命名模板 -->
        <div v-show="sec === 'storage'" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-violet-600 text-white">TEMPLATE</span>
            <span class="text-sm font-semibold text-slate-700">命名模板</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="staging（录制中）" auto>
              <input class="cfgtext max-w-full" v-auto-width :value="draft('output.staging', str('output', 'staging'))"
                @input="setDraft('output.staging', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="staging 命名模板" auto>
              <input class="cfgtext font-mono max-w-full" type="text" spellcheck="false" v-auto-width
                :value="draft('recorder.staging_template', str('recorder', 'staging_template'))"
                @input="setDraft('recorder.staging_template', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="archive（成品）" auto>
              <input class="cfgtext max-w-full" v-auto-width :value="draft('output.archive', str('output', 'archive'))"
                @input="setDraft('output.archive', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="archive 命名模板" auto>
              <input class="cfgtext font-mono max-w-full" type="text" spellcheck="false" v-auto-width
                :value="draft('recorder.file_template', str('recorder', 'file_template'))"
                @input="setDraft('recorder.file_template', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
          </div>
        </div>

        <!-- 单文件切分 -->
        <div v-show="sec === 'storage'" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-blue-600 text-white">SPLIT</span>
            <span class="text-sm font-semibold text-slate-700">单文件切分</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="单场时长上限（秒）">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.max_duration', num('recorder', 'max_duration', 1800))"
                @input="setDraft('recorder.max_duration', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="单片大小上限（MB）">
              <input class="cfgnum" type="number" min="0" :value="draft('recorder.max_size_mb', num('recorder', 'max_size_mb', 500))"
                @input="setDraft('recorder.max_size_mb', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
          </div>
        </div>

        <!-- 落盘归档 -->
        <div v-show="sec === 'storage'" data-sec="storage" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-emerald-600 text-white">ARCHIVE</span>
            <span class="text-sm font-semibold text-slate-700">落盘归档</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="归档后删除原件">
              <SwToggle :model-value="deleteSource" :disabled="mergeOn" @update:model-value="(v) => deleteSource = v" />
            </FieldRow>
            <FieldRow label="自动合并分片为成品">
              <SwToggle :model-value="flag('output', 'archive_merge_enabled')" @update:model-value="(v) => setField('output.archive_merge_enabled', v)" />
            </FieldRow>
            <template v-if="mergeOn">
              <FieldRow label="合并方式（直拼快无损·重编最丝滑）">
                <SelDropdown
                  :model-value="flag('output', 'archive_merge_copy') ? 'copy' : 'reencode'"
                  :options="mergeMethodOptions"
                  class="w-44"
                  @update:model-value="(v) => setField('output.archive_merge_copy', v === 'copy')"
                />
              </FieldRow>
              <FieldRow label="合并模式">
                <SelDropdown
                  :model-value="str('output', 'archive_merge_mode') || 'duration'"
                  :options="mergeModes"
                  class="w-44"
                  @update:model-value="(v) => setField('output.archive_merge_mode', v)"
                />
              </FieldRow>
              <template v-if="!mergeDuration">
                <FieldRow label="每几个分片合成一个成品">
                  <input class="cfgnum" type="number" min="1" :value="draft('output.archive_merge_parts_per_group', num('output', 'archive_merge_parts_per_group', 3))"
                    @input="setDraft('output.archive_merge_parts_per_group', ($event.target as HTMLInputElement).value)" />
                </FieldRow>
              </template>
              <template v-else>
                <FieldRow label="合并触发最低时长（秒）">
                  <input class="cfgnum" type="number" min="0" :value="draft('output.archive_merge_max_duration_sec', num('output', 'archive_merge_max_duration_sec', 7200))"
                    @input="setDraft('output.archive_merge_max_duration_sec', ($event.target as HTMLInputElement).value)" />
                </FieldRow>
                <FieldRow label="合并触发最低体积（MB）">
                  <input class="cfgnum" type="number" min="0" :value="draft('output.archive_merge_max_size_mb', num('output', 'archive_merge_max_size_mb', 2048))"
                    @input="setDraft('output.archive_merge_max_size_mb', ($event.target as HTMLInputElement).value)" />
                </FieldRow>
              </template>
              <FieldRow label="合并后删除原始分片">
                <SwToggle :model-value="flag('output', 'archive_merge_delete_parts')" @update:model-value="(v) => setField('output.archive_merge_delete_parts', v)" />
              </FieldRow>
            </template>
            <FieldRow label="最小归档体积（MB）">
              <input class="cfgnum" type="number" min="0" :value="draft('output.min_archive_mb', num('output', 'min_archive_mb'))"
                @input="setDraft('output.min_archive_mb', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
          </div>
        </div>

        <!-- 磁盘水位（全局） -->
        <div v-show="sec === 'storage'" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-amber-600 text-white">DISK</span>
            <span class="text-sm font-semibold text-slate-700">磁盘水位（全局）</span>
            <span class="ml-auto text-[11px] text-slate-400">默认档，平台可覆盖</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="告警水位（% · 全局）">
              <input
                class="cfgnum"
                type="number"
                min="0"
                max="100"
                :value="pdraft('profiles.default.disk_watermark.warn_pct', numPath('profiles.default.disk_watermark.warn_pct', 15))"
                @input="setPdraft('profiles.default.disk_watermark.warn_pct', ($event.target as HTMLInputElement).value)"
                @blur="commitProfile('profiles.default.disk_watermark.warn_pct', pdrafts['profiles.default.disk_watermark.warn_pct'], 'num')"
                @keyup.enter="commitProfile('profiles.default.disk_watermark.warn_pct', pdrafts['profiles.default.disk_watermark.warn_pct'], 'num')"
              />
            </FieldRow>
            <FieldRow label="停录水位（% · 全局）">
              <input
                class="cfgnum"
                type="number"
                min="0"
                max="100"
                :value="pdraft('profiles.default.disk_watermark.stop_pct', numPath('profiles.default.disk_watermark.stop_pct', 5))"
                @input="setPdraft('profiles.default.disk_watermark.stop_pct', ($event.target as HTMLInputElement).value)"
                @blur="commitProfile('profiles.default.disk_watermark.stop_pct', pdrafts['profiles.default.disk_watermark.stop_pct'], 'num')"
                @keyup.enter="commitProfile('profiles.default.disk_watermark.stop_pct', pdrafts['profiles.default.disk_watermark.stop_pct'], 'num')"
              />
            </FieldRow>
            <FieldRow label="硬预留空间（GB · 全局）">
              <input
                class="cfgnum"
                type="number"
                min="0"
                :value="pdraft('profiles.default.disk_watermark.reserve_bytes', Math.round(numPath('profiles.default.disk_watermark.reserve_bytes', 5368709120) / 1024 ** 3))"
                @input="setPdraft('profiles.default.disk_watermark.reserve_bytes', ($event.target as HTMLInputElement).value)"
                @blur="commitBytesGb('profiles.default.disk_watermark.reserve_bytes', pdrafts['profiles.default.disk_watermark.reserve_bytes'])"
                @keyup.enter="commitBytesGb('profiles.default.disk_watermark.reserve_bytes', pdrafts['profiles.default.disk_watermark.reserve_bytes'])"
              />
            </FieldRow>
          </div>
        </div>

        <!-- 后处理队列（通用 worker 配置） -->
        <div v-show="sec === 'queue'" data-sec="queue" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-purple-600 text-white">QUEUE</span>
            <span class="text-sm font-semibold text-slate-700">队列</span>
            <span class="ml-auto text-[11px] text-slate-400">通用 worker 配置</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="并发 worker">
              <input class="cfgnum" type="number" min="1" :value="draft('post.workers', num('post', 'workers', 2))"
                @input="setDraft('post.workers', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="按 CPU 自适应并发">
              <SwToggle :model-value="flag('post', 'adaptive_concurrency')" @update:model-value="(v) => setField('post.adaptive_concurrency', v)" />
            </FieldRow>
            <FieldRow label="CPU 高水位（%）">
              <input class="cfgnum" type="number" min="1" max="100" step="1"
                :disabled="!flag('post', 'adaptive_concurrency')"
                :value="draft('post.cpu_high_pct', num('post', 'cpu_high_pct', 80))"
                @input="setDraft('post.cpu_high_pct', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="CPU 低水位（%）">
              <input class="cfgnum" type="number" min="0" max="100" step="1"
                :disabled="!flag('post', 'adaptive_concurrency')"
                :value="draft('post.cpu_low_pct', num('post', 'cpu_low_pct', 55))"
                @input="setDraft('post.cpu_low_pct', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
          </div>
        </div>

        <!-- 后处理管道（具体处理项） -->
        <div v-show="sec === 'pipeline'" data-sec="pipeline" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-purple-600 text-white">PIPE</span>
            <span class="text-sm font-semibold text-slate-700">管道</span>
          </div>
          <div class="px-5 py-2">
            <div v-if="!pipelineStages.length" class="py-4 text-sm text-slate-500">
              未配置任何处理项
            </div>
            <div class="flex flex-col gap-2">
              <div
                v-for="(s, i) in pipelineStages"
                :key="`${s.name}-${i}`"
                class="rounded-xl border border-slate-100 px-3.5 py-3 transition-colors hover:border-slate-200 hover:bg-slate-50/40"
              >
                <div class="flex items-center gap-3">
                  <span class="w-5 h-5 rounded-full bg-slate-100 text-[10px] font-bold text-slate-500 flex items-center justify-center shrink-0 tabular-nums">
                    {{ i + 1 }}
                  </span>
                  <span class="text-[13px] font-semibold text-slate-700">{{ stageLabel(s.name) }}</span>
                  <code class="text-[10px] font-mono text-slate-400 bg-slate-100/70 px-1.5 py-0.5 rounded">{{ s.name }}</code>
                  <div class="ml-auto shrink-0 flex justify-end w-[300px]">
                    <SwToggle :model-value="s.enabled" @update:model-value="(v) => toggleStage(i, v)" />
                  </div>
                </div>

                <div v-if="s.name === 'extract_cover'" class="mt-2.5 ml-8 flex items-center gap-3">
                  <span class="flex-1 text-[11px] text-slate-400">取帧秒数（空 = 自动中点）</span>
                  <div class="shrink-0 flex justify-end w-[300px]">
                    <input
                      class="cfgnum"
                      type="number"
                      min="0"
                      step="0.1"
                      :value="optNum(s, 'at_sec')"
                      @change="setStageNum(i, 'at_sec', $event)"
                    />
                  </div>
                </div>

                <div v-if="s.name === 'audio_convert'" class="mt-2.5 ml-8 flex flex-col gap-2 border-l-2 border-slate-100 pl-3">
                  <div class="flex items-center gap-3">
                    <span class="flex-1 text-[11px] text-slate-400">目标编码</span>
                    <div class="shrink-0 flex justify-end w-[300px]">
                      <SelDropdown
                        class="w-44"
                        :model-value="optStr(s, 'codec') || 'aac'"
                        :options="AUDIO_CODECS"
                        @update:model-value="(v) => setStageOption(i, 'codec', v)"
                      />
                    </div>
                  </div>
                  <div class="flex items-center gap-3">
                    <span class="flex-1 text-[11px] text-slate-400">码率</span>
                    <div class="shrink-0 flex justify-end w-[300px]">
                      <input
                        class="cfgnum"
                        type="text"
                        placeholder="128k"
                        :value="optStr(s, 'bitrate')"
                        @change="setStageStr(i, 'bitrate', $event)"
                      />
                    </div>
                  </div>
                  <div class="flex items-center gap-3">
                    <span class="flex-1 text-[11px] text-slate-400">保留原文件</span>
                    <div class="shrink-0 flex justify-end w-[300px]">
                      <SwToggle
                        :model-value="optBool(s, 'keep_original')"
                        @update:model-value="(v) => setStageOption(i, 'keep_original', v)"
                      />
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>

        <!-- 告警渠道配置 -->
        <div v-show="sec === 'alert'" data-sec="alert" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-orange-600 text-white">ALERT</span>
            <span class="text-sm font-semibold text-slate-700">告警渠道</span>
            <span class="text-[11px] text-slate-400">{{ alertSub }}</span>
            <button
              class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
              :disabled="alertBusy || !alert?.channels"
              @click="testAlert"
            >
              {{ alertBusy ? '发送中…' : '发送测试' }}
            </button>
          </div>
          <div class="px-5 py-3 flex flex-col gap-3">
            <FieldRow label="通用 Webhook（留空 = 仅通知中心）" auto>
              <input class="cfgtext max-w-full" v-auto-width :value="alertForm.webhook"
                placeholder="https://…" @input="alertForm.webhook = ($event.target as HTMLInputElement).value" />
            </FieldRow>
            <FieldRow label="去重窗口（秒）">
              <input class="cfgnum" type="number" min="0" :value="alertForm.minInterval"
                @input="alertForm.minInterval = Number(($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="只通知这些事件（逗号分隔，留空 = 全部）" auto>
              <input class="cfgtext max-w-full" v-auto-width :value="alertForm.notifyOn"
                placeholder="disk_low, record_failed" @input="alertForm.notifyOn = ($event.target as HTMLInputElement).value" />
            </FieldRow>

            <div class="rounded-xl border border-slate-200/80 overflow-hidden mt-1">
              <div class="px-3.5 py-2 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="text-xs font-semibold text-slate-700">渠道列表</span>
                <span class="text-[10px] text-slate-400">凭据只写不回显，已保存的地址显示为 ***</span>
                <button class="ml-auto text-[11px] text-blue-600 hover:text-blue-700" @click="addAlertChannel">+ 添加渠道</button>
              </div>
              <div class="p-2 flex flex-col gap-2">
                <div v-if="!alertForm.channels.length" class="px-2 py-3 text-[12px] text-slate-500">
                  尚未配置任何外部渠道。录制异常只会进通知中心，不会推送到手机。
                </div>
                <div
                  v-for="(c, i) in alertForm.channels"
                  :key="i"
                  class="rounded-lg border border-slate-200 bg-white p-2 flex flex-wrap items-center gap-2"
                >
                  <SelDropdown
                    class="w-36"
                    :model-value="c.kind"
                    :options="ALERT_KINDS"
                    @update:model-value="(v) => (alertForm.channels[i].kind = v)"
                  />
                  <input class="cfgtext flex-1 min-w-[220px]" :value="c.url" placeholder="URL / Token / 目标地址"
                    @input="alertForm.channels[i].url = ($event.target as HTMLInputElement).value" />
                  <input class="cfgtext w-48" :value="c.extra" placeholder="附加参数（可空）"
                    @input="alertForm.channels[i].extra = ($event.target as HTMLInputElement).value" />
                  <button class="text-[11px] text-slate-400 hover:text-rose-600" @click="removeAlertChannel(i)">删除</button>
                </div>
              </div>
            </div>

            <div class="flex items-center gap-2 pt-1">
              <span class="text-[11px] text-slate-400">保存后立即热重载，无需重启。</span>
              <button
                class="ml-auto px-3 py-1.5 rounded-lg bg-blue-600 text-white text-[12px] font-medium hover:bg-blue-700 disabled:opacity-50"
                :disabled="alertSaving"
                @click="saveAlertForm"
              >
                {{ alertSaving ? '保存中…' : '保存告警配置' }}
              </button>
            </div>
          </div>
        </div>

        <!-- 指标导出 -->
        <div v-show="sec === 'observe'" data-sec="observe" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">METRIC</span>
            <span class="text-sm font-semibold text-slate-700">指标导出</span>
          </div>
          <div class="px-5 py-2">
            <FieldRow label="开启 /metrics">
              <SwToggle :model-value="flag('observe', 'prometheus')" @update:model-value="(v) => setField('observe.prometheus', v)" />
            </FieldRow>
            <FieldRow label="指标路径" auto>
              <input class="cfgtext max-w-full" v-auto-width :value="draft('observe.metrics_path', str('observe', 'metrics_path') || '/metrics')"
                @input="setDraft('observe.metrics_path', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
            <FieldRow label="room 标签长度">
              <input class="cfgnum" type="number" min="1" max="64" :value="draft('observe.room_label_len', num('observe', 'room_label_len', 8))"
                @input="setDraft('observe.room_label_len', ($event.target as HTMLInputElement).value)" />
            </FieldRow>
          </div>
        </div>

        <!-- 鉴权 -->
        <div v-show="sec === 'auth'" data-sec="auth" class="card border overflow-hidden">
          <div class="card-head px-5 py-3 flex items-center gap-2">
            <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">AUTH</span>
            <span class="text-sm font-semibold text-slate-700">鉴权</span>
            <span class="text-xs text-slate-500">{{ info?.auth_enabled ? '已启用' : '未启用 · 设置密码即启用' }}</span>
          </div>
          <div class="px-5 py-4 flex items-center gap-2">
            <div class="relative flex-1">
              <input
                v-model="password"
                :type="showPassword ? 'text' : 'password'"
                placeholder="访问密码"
                class="w-full px-3 py-2 pr-10 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200"
                @keyup.enter="login"
              />
              <button
                type="button"
                class="absolute right-1.5 top-1/2 -translate-y-1/2 w-7 h-7 flex items-center justify-center rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100"
                :title="showPassword ? '隐藏' : '显示'"
                @click="showPassword = !showPassword"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z" />
                  <circle cx="12" cy="12" r="2.6" />
                  <path v-if="showPassword" d="M4 20 20 4" />
                </svg>
              </button>
            </div>
            <button
              type="button"
              class="px-4 py-2 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700 disabled:opacity-50"
              :disabled="authBusy"
              @click="login"
            >
              {{ info?.auth_enabled ? '登录' : '设置密码并登录' }}
            </button>
            <button
              v-if="info?.auth_enabled"
              type="button"
              class="px-4 py-2 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50"
              @click="logout"
            >
              登出
            </button>
          </div>
        </div>

          </div>
        </div>
      </div>

    <ProxyConfigModal v-if="proxyOpen" @close="proxyOpen = false" />
    <CacheModal
      v-if="cacheOpen"
      :cache="cache"
      :covers="covers"
      :cache-busy="cacheBusy"
      :covers-busy="coversBusy"
      @close="cacheOpen = false"
      @clear-cache="clearCache"
      @clear-cover="clearCovers"
    />
    <PlatformConfigModal
      v-if="editingPlatform"
      :platform="editingPlatform"
      :value="platformSettings"
      :saving="platformSaving"
      @close="editingPlatform = null"
      @save="savePlatform"
      @pick="addBaoyuRooms"
    />
  </div>
</template>