<!-- 主页面 4：系统设置（版式照搬 girlscam SystemView）。
     左侧 w-44 分区导航 + 右侧滚动内容 + 顶部未保存提示条。
     内容 = 平台凭据 + 域 Profile + recorder / record / net / output / post / observe / monitor 段
     + 磁盘水位 + 鉴权 + 通知中心。所有字段走单字段更新（不整份 PUT）。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useAppStore } from '../stores/app'
import { api } from '../api/client'
import RuntimeTopology from '../components/RuntimeTopology.vue'
import { useConfigForm } from './settings/useConfigForm'
import { useOverviewData } from './settings/useOverviewData'
import { useProxyStatus } from './settings/useProxyStatus'
import { useAlertStatus } from './settings/useAlertStatus'
import OverviewSection from './settings/OverviewSection.vue'
import RecordSection from './settings/RecordSection.vue'
import PlatformSection from './settings/PlatformSection.vue'
import PipelineSection from './settings/PipelineSection.vue'
import NetworkSection from './settings/NetworkSection.vue'
import SystemSection from './settings/SystemSection.vue'
import ArchiveSection from './settings/ArchiveSection.vue'
import PlatformConfigModal from '../components/PlatformConfigModal.vue'
import CacheModal from '../components/CacheModal.vue'
import { describeError, ui } from '../stores/ui'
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
import soopIcon from '../assets/soop.png'
import type {
  BaoyuTokenState,
  PandatvStateReply,
  SoopStateReply,
  Platform,
} from '../api/types'

const store = useAppStore()

const {
  settings,
  obj,
  dirty,
  saving,
  saveAll,
} = useConfigForm()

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
  soop: soopIcon,
}
/** 自带底色的整图图标（App 图标），铺满容器而不是白底留白。 */
const FULL_BLEED_ICONS = new Set(['baoyu', 'duocai', 'soop'])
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
 *
 * Pandatv 例外：三态口径不同（is_login/is_adult/net_fail，见 docs/04），
 * 折算成 map 的三态——已登录=member，其余=none；net_fail 保持原值不误报。
 */
const loginStateMap = ref<Record<string, 'member' | 'guest' | 'none'>>({})

/** 拉取所有会员登录平台的实时登录态（鲍鱼 / 多彩 / Pandatv 各有 /state 端点）。 */
async function loadLoginStates(): Promise<void> {
  const loaders: Record<
    string,
    () => Promise<BaoyuTokenState | PandatvStateReply | SoopStateReply>
  > = {
    baoyu: api.baoyuState,
    duocai: api.duocaiState,
    pandatv: api.pandatvState,
    soop: api.soopState,
  }
  const ids = (store.platforms || [])
    // pandatv/soop 的账号登录是固定能力，不依赖能力位是否下发成功。
    .filter(
      (p) =>
        (p.capabilities?.login || p.id === 'pandatv' || p.id === 'soop') && loaders[p.id],
    )
    .map((p) => p.id)
  await Promise.all(
    ids.map(async (id) => {
      try {
        const st = await loaders[id]()
        const active =
          'active' in st
            ? st.active
            : st.net_fail || !st.is_login
              ? ('none' as const)
              : ('member' as const)
        loginStateMap.value = { ...loginStateMap.value, [id]: active }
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
/** 平台卡片自定义顺序：命中列表的按此先后，未命中的排后面（保持后端原序）。 */
const PLATFORM_ORDER = ['stripchat', 'fc2', 'pandatv', 'soop', 'bigo']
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
 * 不在 platformList 里，所以在「取流拓扑」里单独画一条分支。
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

// 概览/系统运行态统一来自单例组合式函数（E-01）
const { info, refreshInfo, cache, cacheBusy, cacheOpen, loadCache, clearCache, covers,
  coversBusy, loadCovers, clearCovers } = useOverviewData()
const { loadProxy } = useProxyStatus()
const { alert, alertBusy, loadAlert, alertSub, testAlert } = useAlertStatus()

// ---------------------------------------------------------------- 鉴权

// ---------------------------------------------------------------- 系统信息
let sysTimer: ReturnType<typeof setInterval> | null = null
let cacheTimer: ReturnType<typeof setInterval> | null = null
onMounted(async () => {
  await refreshInfo()
  await Promise.all([
    loadCache(),
    loadCovers(),
    loadProxy(),
    loadAlert(),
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
 * 再调取流引擎参数，最后是存储 / 搬运 / 加工 / 全局设置。
 *
 * 「每个平台怎么拿到明文流」不再单独占一个分区，而是画进「取流拓扑」：
 * HLS 分片调度、FLV GOP 切段是**共用的下游引擎**，而抖音 a_bogus 签名、
 * Stripchat MOUFLON 私有加密、鲍鱼会员 Token 属于平台差异层，混在一起会
 * 让人以为「协议通道」里的参数对所有平台一视同仁。
 */
const groups = computed<SecGroup[]>(() => [
  {
    id: 'overview',
    label: '概览',
    items: [
      { id: 'overview', label: '运行概览' },
      { id: 'topology', label: '取流拓扑' },
    ],
  },
  {
    id: 'platform',
    label: '平台接入',
    items: [{ id: 'platform', label: '平台列表' }],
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
/** 右侧滚动容器：切分区要把它滚回顶部，而不是滚 window（页面本身不滚）。 */
const contentRef = ref<HTMLElement | null>(null)
function goSection(id: string): void {
  sec.value = id
  contentRef.value?.scrollTo({ top: 0, behavior: 'smooth' })
}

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
      <div ref="contentRef" class="flex-1 overflow-auto pr-1">
        <div class="flex flex-col gap-4 pb-6 max-w-5xl mx-auto w-full">

        <!-- 概览：必须跟其它域一样按 `sec` 门控，否则任何分区都先显示概览，
             点击侧栏看起来「没变化」（E-01 拆分时漏掉了这层 v-show）。 -->
        <div v-show="sec === 'overview'" data-sec="overview" class="flex flex-col gap-4">
          <OverviewSection />
        </div>

        <!-- 取流拓扑：L1–L5 主链路 + 平台解密路径 + Agora/WebRTC + Infra，一张纵向设计图 -->
        <div v-show="sec === 'topology'" data-sec="topology">
          <RuntimeTopology
            :decrypt-groups="decryptGroups"
            :crack-steps="crackSteps"
            :baoyu-children="BAOYU_CHILDREN"
            :webrtc-steps="WEBRTC_STEPS"
            :audio-modes="audioModes"
            :sign-testing="signTesting"
            :sign-test-result="signTestResult"
            @sign="runAgoraSignTest"
          />
        </div>

        <!-- 录制参数（全局 + 拉流） -->
        <RecordSection :sec="sec" />

        <div v-show="sec === 'network'" data-sec="network">
          <NetworkSection />
        </div>

        <!-- 平台管理 -->
        <PlatformSection
          :sec="sec"
          :groups="platformGroups"
          :cred-badge="credBadge"
          :platform-icon="platformIcon"
          :is-full-bleed="isFullBleed"
          :icon-width="iconWidth"
          @open="openPlatform"
        />

        <div v-show="sec === 'storage'" data-sec="storage" class="space-y-4">
          <ArchiveSection />
        </div>

        <!-- 后处理（队列 / 管道） -->
        <PipelineSection :sec="sec" />

        <!-- 系统与运维：告警渠道 / 指标导出 / 鉴权 -->
        <SystemSection
          :sec="sec"
          :auth-enabled="!!info?.auth_enabled"
          :alert-sub="alertSub"
          :alert-busy="alertBusy"
          :can-test="!!alert?.channels"
          @test="testAlert"
          @changed="refreshInfo"
        />

          </div>
        </div>
      </div>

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