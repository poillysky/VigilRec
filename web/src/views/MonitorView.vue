<!-- 主页面 1：监控列表（结构与 girlscam 的 MonitorView 一致）。
     顶部添加表单（平台 + 多行批量地址 + 添加）→ 列表卡（平台筛选 + 计数 +
     轮询提示 + 刷新）→ 8 列表格：启用 / 主播 / 直播间 / 平台 / 状态 /
     正在录制 / 已录制 / 操作。
     平台凭据 / 域 Profile / 录制节奏 / 网络 / 落盘 / 后处理全部收进「系统设置」。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useAppStore } from '../stores/app'
import { api } from '../api/client'
import { coverNameUrl, coverUrl } from '../api/cover'
import SelDropdown from '../components/SelDropdown.vue'
import SwToggle from '../components/SwToggle.vue'
import { describeError, ui } from '../stores/ui'
import {
  PLATFORM_CATEGORY_LABELS,
  PLATFORM_CATEGORY_ORDER,
  platformCategoryOf,
  type PlatformCategoryKey,
} from '../platformCategory'
import type { LiveStatusMeta, NsfwRoom, Room } from '../api/types'

const store = useAppStore()

const newUrl = ref('')
const newPlatform = ref('')
const newCategory = ref<PlatformCategoryKey>('domestic')
const newName = ref('')
const creating = ref(false)
const refreshing = ref(false)
const filterPlatform = ref('')

// 本地乐观态（对齐 girlscam `overrides`）：点「开始/停止」后，后端状态要等
// 一两次 SSE `rooms` 帧才回来，期间 `rt.state` 还是旧值，状态列会「闪一下」。
// 这里先本地置 `starting`/`stopping`，让按钮那一刻就显示「连接中…/封装转移中…」；
// 一旦后端 SSE 状态真的切换到目标态（或超时兜底），就把 override 清掉。
//   starting：等到 rt.state 变成 Recording/Starting/Resolving/Backoff/Failed 或超时即清；
//   stopping：等到 rt.state 变成 Finalizing/Idle 且未在录，或超时即清。
type Override = 'starting' | 'stopping' | 'checking'
const overrides = reactive<Record<string, { kind: Override; until: number }>>({})
const OVERRIDE_TIMEOUT_MS = 20000

function setOverride(roomId: string, kind: Override): void {
  overrides[roomId] = { kind, until: Date.now() + OVERRIDE_TIMEOUT_MS }
}
function overrideOf(roomId: string): Override | '' {
  const o = overrides[roomId]
  if (!o) return ''
  if (Date.now() > o.until) {
    delete overrides[roomId]
    return ''
  }
  return o.kind
}
/// 后端状态已切换到目标态 → 清掉对应 override（watcher 与渲染时都会调）。
function reconcileOverride(roomId: string): void {
  const o = overrides[roomId]
  if (!o) return
  // checking 是「点录制后先即时探测房间状态」的中间态，由 start() 自己切换，
  // 不跟后端状态对账（此时后端还没开始跑）。
  if (o.kind === 'checking') return
  const rt = store.runtimeOf(roomId)
  if (o.kind === 'starting') {
    // 注意 **Probing 不能清**：手动开录时后端第一帧就是 Probing，若此时清掉
    // 乐观态，按钮会闪回「开始录制」（Probing 不在 isConnecting 口径里），
    // 看起来就像点了没反应、要等一阵才变。等真正进入 Starting/Resolving/
    // Recording，或失败/退避，再交给后端状态。
    if (
      rt.state === 'Starting' ||
      rt.state === 'Resolving' ||
      rt.state === 'Recording' ||
      rt.state === 'Finalizing' ||
      rt.state === 'Backoff' ||
      rt.state === 'Failed'
    ) {
      delete overrides[roomId]
    }
  } else {
    // stopping：等后端进入 Finalizing（封装转移）或彻底 Idle 且未在录
    if (rt.state === 'Finalizing') delete overrides[roomId]
    else if ((rt.state === 'Idle' || rt.state === 'Paused') && !rt.recorder) {
      delete overrides[roomId]
    }
  }
}

/**
 * 添加房间时可选平台：只列真正的直播平台，顺序固定为
 * 抖音 → 鲍鱼盒子 → 多彩 → Stripchat → FC2 → Pandatv → BIGO → 其他 → 通用直链（通用永远最后）。
 * 收流通道（`kind: 'transport'`，目前是 Agora）没有房间号，选它没意义——
 * 贴一条 `agora://` 链接，`detect_platform` 会自动识别。
 */
const PLATFORM_ORDER = [
  'douyin',
  'baoyu',
  'duocai',
  'stripchat',
  'fc2',
  'pandatv',
  'bigo',
  'chaturbate',
  'cam4',
  'camsoda',
  'amateurtv',
  'generic',
]

/**
 * live_status 词表：label/color 只从后端 `/api/meta/live-statuses` 取，
 * 前端不再维护第二份 if-chain（后端加状态时这里不会静默落到「离线」）。
 */
const liveMeta = ref<Record<string, LiveStatusMeta>>({})
const LIVE_COLOR_CLASS: Record<string, string> = {
  green: 'text-green-600',
  fuchsia: 'text-fuchsia-600',
  orange: 'text-orange-600',
  indigo: 'text-indigo-600',
  cyan: 'text-cyan-600',
  slate: 'text-slate-400',
  amber: 'text-amber-600',
  red: 'text-red-600',
}
function orderByPlatform<T extends { id: string }>(arr: T[]): T[] {
  const rank = (id: string) => {
    const i = PLATFORM_ORDER.indexOf(id)
    return i < 0 ? PLATFORM_ORDER.length : i
  }
  return arr.slice().sort((a, b) => rank(a.id) - rank(b.id))
}
/** 真正的直播平台（排除 Agora 这类收流通道）。 */
const platformList = computed(() =>
  store.platforms.filter((p) => (p.kind ?? 'platform') === 'platform'),
)
/** 平台维度：只列当前有平台的分类，避免出现空分类。 */
const categoryOptions = computed(() => {
  const present = new Set(platformList.value.map((p) => platformCategoryOf(p)))
  return PLATFORM_CATEGORY_ORDER.filter((k) => present.has(k)).map((k) => ({
    value: k,
    label: PLATFORM_CATEGORY_LABELS[k],
  }))
})
const platformOptions = computed(() =>
  orderByPlatform(platformList.value.filter((p) => platformCategoryOf(p) === newCategory.value)).map(
    (p) => ({ value: p.id, label: p.name || p.id }),
  ),
)
// 维度定平台：切维度后若当前平台不属于该维度，自动落到该维度第一个平台。
watch(
  platformOptions,
  (opts) => {
    if (!opts.length) {
      newPlatform.value = ''
      return
    }
    if (!opts.some((o) => o.value === newPlatform.value)) newPlatform.value = opts[0].value
  },
  { immediate: true },
)
// 平台列表晚于首屏，或某分类下暂时没有平台：把维度收敛到第一个有平台的分类。
watch(
  categoryOptions,
  (opts) => {
    if (!opts.length) return
    if (!opts.some((o) => o.value === newCategory.value)) {
      newCategory.value = opts[0].value as PlatformCategoryKey
    }
  },
  { immediate: true },
)
const filterOptions = computed(() =>
  [{ value: '', label: '全部平台' }].concat(
    orderByPlatform(
      // 只列「下面实际有房间」的平台（参考 girlscam 行为），按固定平台顺序排列。
      [...new Set(store.rooms.map((r) => r.platform).filter(Boolean))].map((id) => ({ id })),
    ).map((p) => ({ value: p.id, label: platformName.value(p.id) })),
  ),
)
const platformName = computed(() => {
  const map = new Map<string, string>()
  for (const p of store.platforms) map.set(p.id, p.name || p.id)
  return (id: string) => map.get(id) ?? id
})

// 鲍鱼是聚合平台，平台列要显示「鲍鱼盒子-半糖」这种「父平台-子平台」结构。
// 房间 URL 里只有 `子平台ID/房间ID`，子平台名只能从 `/api/platforms/baoyu/platforms`
// 取；列表返回后缓存到内存，失败就退回父平台名，不阻塞列表渲染。
//
// 子平台名同时落到 localStorage：刷新页面时先同步读缓存，首屏直接就是
// 「鲍鱼盒子-杏仁直播」，不会先闪一下「鲍鱼盒子」再跳成二级名；随后接口回来
// 再用最新名称覆盖缓存。缓存只做首屏加速，损坏/不可用直接忽略。
const BAOYU_NAMES_KEY = 'vigilrec.baoyu.platNames'
function loadBaoyuNames(): Map<number, string> {
  try {
    const raw = localStorage.getItem(BAOYU_NAMES_KEY)
    if (!raw) return new Map()
    const rows = JSON.parse(raw) as unknown
    if (!Array.isArray(rows)) return new Map()
    const m = new Map<number, string>()
    for (const row of rows) {
      if (Array.isArray(row) && typeof row[0] === 'number' && typeof row[1] === 'string') {
        m.set(row[0], row[1])
      }
    }
    return m
  } catch {
    return new Map()
  }
}
const baoyuPlatNames = ref<Map<number, string>>(loadBaoyuNames())
let baoyuNamesLoading = false
let baoyuNamesTried = false
async function ensureBaoyuPlatNames(): Promise<void> {
  if (baoyuNamesLoading || baoyuNamesTried) return
  if (!store.rooms.some((r) => r.platform === 'baoyu')) return
  baoyuNamesLoading = true
  baoyuNamesTried = true
  try {
    const d = await api.baoyuPlatforms()
    const m = new Map<number, string>()
    for (const p of d.platforms ?? []) m.set(p.id, p.name)
    baoyuPlatNames.value = m
    try {
      localStorage.setItem(BAOYU_NAMES_KEY, JSON.stringify([...m]))
    } catch {
      // 隐私模式/配额满：缓存写不进去只影响下次首屏速度，不影响显示。
    }
  } catch {
    // 平台名只是展示增强：拿不到就保持「鲍鱼盒子」，不重试避免每轮刷新都打上游。
  } finally {
    baoyuNamesLoading = false
  }
}
watch(
  () => store.rooms.some((r) => r.platform === 'baoyu'),
  (has) => {
    if (has) void ensureBaoyuPlatNames()
  },
  { immediate: true },
)

/** 从房间 URL 解出鲍鱼子平台 ID（兼容 `baoyu://449/x` 与 `449/x`）。 */
function baoyuPlatId(url: string): number | null {
  const head = url.trim().replace(/^baoyu:\/\//i, '').split('/')[0] ?? ''
  const id = Number(head)
  return Number.isFinite(id) && id > 0 ? id : null
}

/** 平台列的展示名：鲍鱼带子平台名（`鲍鱼盒子-半糖`），其它平台原样。 */
function roomPlatformLabel(room: Room): string {
  const base = platformName.value(room.platform)
  if (room.platform !== 'baoyu') return base
  const id = baoyuPlatId(room.live_url)
  const sub = id == null ? undefined : baoyuPlatNames.value.get(id)
  return sub ? `${base}-${sub}` : base
}

// ------------------------------------------------- 鲍鱼子平台二级下拉 + 房间候选弹窗
// 鲍鱼是聚合站：选区平台后还要再选「子平台」，房间号是「子平台ID/房间ID」。
// 其它平台无房间列表接口，点添加时按输入行并发探测当候选确认。
const isBaoyu = computed(() => newPlatform.value === 'baoyu')
/** 多彩：纯本地六频道（热门/星秀/颜值/新人/舞蹈/交友），也走「频道 → 房间」两级。 */
const isDuocai = computed(() => newPlatform.value === 'duocai')
/** 聚合平台（鲍鱼 / 多彩）共用「子平台二级下拉 + 房间候选弹窗」这套交互。 */
const isAggregator = computed(() => isBaoyu.value || isDuocai.value)
const byPlats = ref<{ id: number; name: string; channel: string; room_count: number }[]>([])
/** byPlats 是为哪个聚合平台加载的；切换平台时据此重拉，避免鲍鱼/多彩子平台串台。 */
const byPlatsFor = ref<string>('')
/** 子平台请求代数：切平台时递增，旧请求晚返回直接丢弃，避免覆盖成上一平台的列表。 */
let byPlatsGen = 0
const byPlat = ref<string>('')
const byPlatOptions = computed(() =>
  byPlats.value.map((p) => ({
    value: String(p.id),
    label: p.room_count > 0 ? `${p.name}（${p.room_count}）` : p.name,
  })),
)
async function loadByPlats(): Promise<void> {
  const forPlat = newPlatform.value
  if (byPlats.value.length && byPlatsFor.value === forPlat) {
    if (forPlat === 'duocai' && !byPlats.value.some((p) => String(p.id) === byPlat.value)) {
      byPlat.value = String(byPlats.value[0]?.id ?? '6')
    }
    return
  }
  const gen = ++byPlatsGen
  byPlats.value = []
  byPlatsFor.value = forPlat
  try {
    const d = forPlat === 'duocai' ? await api.duocaiPlatforms() : await api.baoyuPlatforms()
    // 请求飞行期间用户又切了平台：丢弃这次结果，交给最新一次加载。
    if (gen !== byPlatsGen || newPlatform.value !== forPlat) return
    byPlats.value = (d.platforms ?? []).map((p) => ({
      id: p.id,
      name: p.name,
      channel: p.channel,
      room_count: p.room_count,
    }))
    // 多彩默认热门(6)；切换后若当前选择不属于新列表，回到第一项。
    if (
      forPlat === 'duocai' &&
      !byPlats.value.some((p) => String(p.id) === byPlat.value)
    ) {
      byPlat.value = String(byPlats.value[0]?.id ?? '6')
    }
  } catch (e) {
    if (gen !== byPlatsGen) return
    ui.err(describeError(e))
  }
}
watch(newPlatform, (v) => {
  // 切平台先清空子平台/频道，避免上一平台的值带过去；多彩会在加载后落到热门。
  byPlat.value = ''
  if (v === 'baoyu' || v === 'duocai') void loadByPlats()
  // 分类下拉（放在添加栏）：切平台时回到该平台第一项；
  // 两级分类（BIGO）先落第一组，再取该组第一个地区。
  const groups = newPlatformTabGroups.value
  newTabGroup.value = groups[0]?.value ?? ''
  newTab.value = groups[0]?.tabs[0]?.value || newPlatformTabs.value[0]?.value || 'all'
})

// ------------------------------------------------- 平台专属在线房间弹窗
// BIGO 房间号全局唯一，不需要子平台；但官网列表按地区分 tab，选错地区会
// 看到「在线房间很少」。分类下拉由能力矩阵下发（BIGO 为两级：大洲 → 地区）。
const isBigo = computed(() => newPlatform.value === 'bigo')
const isStripchat = computed(() => newPlatform.value === 'stripchat')
const isFc2 = computed(() => newPlatform.value === 'fc2')

// 在线列表分类（Stripchat / FC2 单级、BIGO 大洲 → 地区两级）全部由后端
// 能力矩阵下发：单级读 `room_tabs`，两级读 `room_tab_groups`，前端不再维护
// 平台专属常量。选项定义见 `crates/sources/src/capability.rs`。

interface CandRoom {
  room_id: string | number
  name: string
  title: string
  cover: string
  online: boolean
  viewers: number
  raw?: string
  probing?: boolean
  live?: boolean
  error?: string
  /** 以下为聚合平台（鲍鱼/多彩）后端额外下发的卡片信息，其它平台缺省不渲染。 */
  city?: string
  paid?: boolean
  price?: number
  pay_unit?: string
  in_pk?: boolean
  channels?: string[]
}

const showByRooms = ref(false)
const byRooms = ref<CandRoom[]>([])
const byRoomsLoading = ref(false)
const bySearch = ref('')
const bySelected = ref<Set<string | number>>(new Set())
const candidateMode = ref<'baoyu' | 'duocai' | 'bigo' | 'stripchat' | 'fc2' | 'nsfw' | 'raw'>('baoyu')
const candidateRooms = ref<CandRoom[]>([])
/** 封面代理用的平台：nsfw 模式下要落到真实平台（chaturbate/cam4），而不是模式名。 */
const candidatePlatform = computed(() =>
  candidateMode.value === 'nsfw' ? nsfwPlatform.value : candidateMode.value,
)
let bySearchTimer: ReturnType<typeof setTimeout> | null = null

async function loadByRooms(): Promise<void> {
  if (candidateMode.value === 'bigo') {
    await loadBigoRooms()
    return
  }
  if (candidateMode.value === 'stripchat') {
    await loadStripchatRooms()
    return
  }
  if (candidateMode.value === 'fc2') {
    await loadFc2Rooms()
    return
  }
  if (candidateMode.value === 'nsfw') {
    await loadNsfwRooms()
    return
  }
  if (!byPlat.value) {
    ui.warn('请先选择子平台或频道')
    return
  }
  byRoomsLoading.value = true
  try {
    const plat = Number(byPlat.value)
    const d =
      candidateMode.value === 'duocai'
        ? await api.duocaiRooms(plat, bySearch.value)
        : await api.baoyuRooms(plat, bySearch.value)
    byRooms.value = (d.rooms ?? []) as CandRoom[]
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

/** 拉当前 BIGO 地区 tab 的在线房间（q 由后端本地过滤）。 */
async function loadBigoRooms(): Promise<void> {
  byRoomsLoading.value = true
  try {
    const d = await api.bigoRooms(newTab.value, bySearch.value)
    byRooms.value = (d.rooms ?? []) as CandRoom[]
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}
function onBySearch(): void {
  if (bySearchTimer) clearTimeout(bySearchTimer)
  bySearchTimer = setTimeout(loadByRooms, 400)
}
// 弹窗里切换子平台必须重新拉列表：455/472 等子平台 id 各不相同，但首屏房间
// 名可能高度重合，不重载就会看起来「换了平台列表没变」。
watch(byPlat, () => {
  if (!showByRooms.value) return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  void loadByRooms()
})
// ------------------------------------------------- Stripchat 分区 + 在线房间
/** 上游报告的总条数，用于「加载更多」。 */
const stripTotal = ref(0)
/** 已向上游请求到的位置（不是展示条数：后端会按关键字本地过滤）。 */
const stripOffset = ref(0)

/** Stripchat 条目 → 通用候选结构（room_id 用 model_id，添加时用 url）。 */
function stripToCand(r: {
  username: string
  model_id: number
  url: string
  online: boolean
  viewers: number
  cover: string
}): CandRoom {
  return {
    room_id: r.model_id,
    name: r.username,
    title: '',
    cover: r.cover,
    online: r.online,
    viewers: r.viewers,
    raw: r.url,
  }
}

/** 拉一页 Stripchat 在线房间；append=true 时按 offset 续接。 */
async function loadStripchatRooms(append = false): Promise<void> {
  byRoomsLoading.value = true
  try {
    const limit = 99
    // offset 语义分两种：无关键字时是「上游已请求条数」；有关键字时后端
    // 会跨页回溯并本地过滤，offset 必须按「已展示的匹配条数」推进，否则续页
    // 会与上游偏移错位、导致重叠或漏页。
    const offset = append ? stripOffset.value : 0
    const d = await api.stripchatRooms(newTab.value, bySearch.value, limit, offset)
    stripTotal.value = d.total ?? 0
    const mapped = (d.rooms ?? []).map(stripToCand)
    const next = append ? [...byRooms.value, ...mapped] : mapped
    byRooms.value = next
    stripOffset.value = bySearch.value.trim() ? next.length : offset + limit
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

/** 打开 Stripchat 在线房间弹窗。 */
async function openStripchatRooms(): Promise<void> {
  candidateMode.value = 'stripchat'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  stripTotal.value = 0
  stripOffset.value = 0
  showByRooms.value = true
  await loadStripchatRooms()
}

/** 批量添加 Stripchat 房间：URL 用 `https://stripchat.com/{username}`。 */
async function addStripchatRoomIds(rooms: CandRoom[]): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform: 'stripchat',
        url: r.raw!,
        name: rooms.length === 1 ? newName.value.trim() || undefined : undefined,
        cover: r.cover || undefined,
        host_name: r.name || undefined,
        live_status: r.online ? 'live' : 'offline',
      })
      ok += 1
    } catch {
      fail += 1
    }
  }
  creating.value = false
  showByRooms.value = false
  newUrl.value = ''
  newName.value = ''
  if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  else ui.err('添加失败')
  await store.refreshRooms()
}

// ------------------------------------------------- FC2 分区 + 在线房间
const fc2Total = ref(0)
/** 已向上游请求到的位置（后端按关键字本地过滤，不能用展示条数）。 */
const fc2Offset = ref(0)

/** FC2 条目 → 通用候选结构（room_id 用数字频道号，raw 用直播间地址）。 */
function fc2ToCand(r: {
  id: string
  name: string
  title: string
  url: string
  cover: string
  online: boolean
  viewers: number
  paid: boolean
  adult: boolean
}): CandRoom {
  return {
    room_id: Number(r.id) || 0,
    name: r.name || r.id,
    title: r.title,
    cover: r.cover,
    online: r.online,
    viewers: r.viewers,
    raw: r.url,
  }
}

async function loadFc2Rooms(append = false): Promise<void> {
  byRoomsLoading.value = true
  try {
    const limit = 120
    // 同 Stripchat：有关键字时后端跨页回溯本地过滤，offset 按「已展示匹配条数」。
    const offset = append ? fc2Offset.value : 0
    const d = await api.fc2Rooms(newTab.value, bySearch.value, limit, offset)
    fc2Total.value = d.total ?? 0
    const mapped = (d.rooms ?? []).map(fc2ToCand)
    const next = append ? [...byRooms.value, ...mapped] : mapped
    byRooms.value = next
    fc2Offset.value = bySearch.value.trim() ? next.length : offset + limit
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

/** 打开 FC2 在线房间弹窗。 */
async function openFc2Rooms(): Promise<void> {
  candidateMode.value = 'fc2'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  fc2Total.value = 0
  fc2Offset.value = 0
  showByRooms.value = true
  await loadFc2Rooms()
}

/** 批量添加 FC2 房间：URL 用 `https://live.fc2.com[/adult]/{id}/`。 */
async function addFc2RoomIds(rooms: CandRoom[]): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform: 'fc2',
        url: r.raw!,
        name: rooms.length === 1 ? newName.value.trim() || undefined : undefined,
        cover: r.cover || undefined,
        host_name: r.name || undefined,
        live_status: r.online ? 'live' : 'offline',
      })
      ok += 1
    } catch {
      fail += 1
    }
  }
  creating.value = false
  showByRooms.value = false
  newUrl.value = ''
  newName.value = ''
  if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  else ui.err('添加失败')
  await store.refreshRooms()
}

// ------------------------------------------------- 通用在线房间（Chaturbate / Cam4）
const nsfwPlatform = ref('')
/** 当前分类；能力矩阵 `room_tabs` 下发，平台切换时重置为第一项。 */
const nsfwTab = ref('all')
const nsfwTabs = computed(
  () => store.platforms.find((p) => p.id === nsfwPlatform.value)?.room_tabs ?? [],
)
const nsfwTotal = ref(0)
/** 已向上游请求到的位置（后端按关键字本地过滤，不能用展示条数）。 */
const nsfwOffset = ref(0)
const nsfwPlatformName = computed(
  () => store.platforms.find((p) => p.id === nsfwPlatform.value)?.name || nsfwPlatform.value,
)
/** 当前平台是否声明了后端代取列表能力（能力矩阵下发，不在前端写平台名）。 */
const newPlatformListable = computed(
  () => !!store.platforms.find((p) => p.id === newPlatform.value)?.capabilities?.room_list,
)
/** 两级分类分组（当前只有 BIGO）：大洲 → 地区，后端 `room_tab_groups` 下发。 */
const newPlatformTabGroups = computed(
  () => store.platforms.find((p) => p.id === newPlatform.value)?.room_tab_groups ?? [],
)
/** 当前选中的第一级分组（单级分类时为空）。 */
const newTabGroup = ref('')
const newTabGroupOptions = computed(() =>
  newPlatformTabGroups.value.map((g) => ({ value: g.value, label: g.label })),
)
/** 添加栏里当前平台的分类标签：单级取 `room_tabs`，两级取当前分组下的地区。 */
const newPlatformTabs = computed(() => {
  const groups = newPlatformTabGroups.value
  if (groups.length) {
    const g = groups.find((x) => x.value === newTabGroup.value) ?? groups[0]
    return g?.tabs ?? []
  }
  return store.platforms.find((p) => p.id === newPlatform.value)?.room_tabs ?? []
})
const newTab = ref('all')
// 两级分类：切第一级（大洲）后落到该组第一个地区。
watch(newTabGroup, () => {
  const first = newPlatformTabs.value[0]?.value
  if (first) newTab.value = first
})
// 弹窗打开时切分类立即重拉：不同分类的房间集合完全不同。
watch(newTab, () => {
  if (!showByRooms.value) return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  if (candidateMode.value === 'bigo') void loadBigoRooms()
  else if (candidateMode.value === 'stripchat') void loadStripchatRooms()
  else if (candidateMode.value === 'fc2') void loadFc2Rooms()
})

function nsfwToCand(r: NsfwRoom): CandRoom {
  return {
    room_id: r.id,
    name: r.name || r.id,
    title: r.title,
    cover: r.cover ?? '',
    online: r.online,
    viewers: r.viewers,
    raw: r.url,
  }
}

async function loadNsfwRooms(append = false): Promise<void> {
  if (!nsfwPlatform.value) return
  byRoomsLoading.value = true
  try {
    const limit = 60
    // 同 Stripchat / FC2：有关键字时 offset 按「已展示匹配条数」推进。
    const offset = append ? nsfwOffset.value : 0
    const d = await api.nsfwRooms(nsfwPlatform.value, nsfwTab.value, bySearch.value, limit, offset)
    nsfwTotal.value = d.total ?? 0
    const mapped = (d.rooms ?? []).map(nsfwToCand)
    const next = append ? [...byRooms.value, ...mapped] : mapped
    byRooms.value = next
    nsfwOffset.value = bySearch.value.trim() ? next.length : offset + limit
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

async function openNsfwRooms(platform: string): Promise<void> {
  candidateMode.value = 'nsfw'
  nsfwPlatform.value = platform
  // 分类在添加栏里选（BIGO 地区下拉同款），打开列表时带过去。
  nsfwTab.value = newTab.value || nsfwTabs.value[0]?.value || 'all'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  nsfwTotal.value = 0
  nsfwOffset.value = 0
  showByRooms.value = true
  await loadNsfwRooms()
}

// 弹窗打开时切换平台要重拉：不同平台的房间集合完全不同。
watch(nsfwPlatform, () => {
  if (!showByRooms.value || candidateMode.value !== 'nsfw') return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  void loadNsfwRooms()
})

async function addNsfwRoomIds(rooms: CandRoom[]): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform: nsfwPlatform.value,
        url: r.raw!,
        name: rooms.length === 1 ? newName.value.trim() || undefined : undefined,
        cover: r.cover || undefined,
        host_name: r.name || undefined,
        room_name: r.title || undefined,
        live_status: r.online ? 'live' : 'offline',
      })
      ok += 1
    } catch {
      fail += 1
    }
  }
  creating.value = false
  showByRooms.value = false
  newUrl.value = ''
  newName.value = ''
  if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  else ui.err('添加失败')
  await store.refreshRooms()
}

function toggleBySel(id: string | number): void {  const s = new Set(bySelected.value)
  if (s.has(id)) s.delete(id)
  else s.add(id)
  bySelected.value = s
}
function toggleBySelAll(): void {
  if (bySelected.value.size === byRooms.value.length) bySelected.value = new Set()
  else bySelected.value = new Set(byRooms.value.map((r) => r.room_id))
}

/** 点「添加」统一先弹候选确认：鲍鱼拉子平台房间，其它平台并发探测输入行。 */
async function openCandidateList(mode: 'all' | 'match'): Promise<void> {
  if (!isAggregator.value) {
    const lines = [...new Set(newUrl.value.split(/[\n,]/).map((l) => l.trim()).filter(Boolean))]
    candidateRooms.value = lines.map((l, i) => ({
      room_id: -(i + 1),
      name: l,
      title: '',
      cover: '',
      online: false,
      viewers: 0,
      raw: l,
      probing: true,
      live: false,
      error: '',
    }))
    candidateMode.value = 'raw'
    bySelected.value = new Set(candidateRooms.value.map((c) => c.room_id))
    bySearch.value = ''
    showByRooms.value = true
    const list = candidateRooms.value
    await Promise.all(
      lines.map(async (raw, i) => {
        const cand = list[i]
        if (!cand) return
        try {
          const d = await api.testPlatform(newPlatform.value, raw)
          cand.name = (d.host_name || '').trim() || raw
          cand.title = (d.room_name || '').trim()
          cand.cover = d.cover || ''
          cand.live = !!d.live
        } catch (e) {
          cand.error = describeError(e) || '解析失败'
        } finally {
          cand.probing = false
        }
      }),
    )
    return
  }
  // 聚合平台（鲍鱼 / 多彩）：拉取子平台/频道房间做候选
  if (!byPlat.value) {
    ui.warn('请先选择子平台或频道')
    return
  }
  const aggMode = isDuocai.value ? 'duocai' : 'baoyu'
  candidateMode.value = aggMode
  bySearch.value = ''
  byRoomsLoading.value = true
  showByRooms.value = true
  try {
    const plat = Number(byPlat.value)
    const d =
      aggMode === 'duocai' ? await api.duocaiRooms(plat, '') : await api.baoyuRooms(plat, '')
    let rooms = (d.rooms ?? []) as CandRoom[]
    if (mode === 'match') {
      const lines = [...new Set(newUrl.value.split(/[\n,]/).map((l) => l.trim()).filter(Boolean))]
      const matched = new Map<string | number, CandRoom>()
      for (const key of lines) {
        const asId = Number(key)
        let hit = rooms.find((r) => String(r.room_id) === key || Number(r.room_id) === asId)
        if (!hit) {
          const kw = key.toLowerCase()
          const hits = rooms.filter((r) =>
            (String(r.name || '') + String(r.title || '')).toLowerCase().includes(kw),
          )
          if (hits.length === 1) hit = hits[0]
          else if (hits.length > 1) {
            hits.forEach((r) => matched.set(r.room_id, r))
            continue
          }
        }
        if (hit) matched.set(hit.room_id, hit)
      }
      rooms = [...matched.values()]
    }
    byRooms.value = rooms
    bySelected.value = mode === 'match' ? new Set(rooms.map((r) => r.room_id)) : new Set()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

async function addBaoyuRoomIds(rooms: CandRoom[], platform: 'baoyu' | 'duocai' = 'baoyu'): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform,
        url: `${Number(byPlat.value)}/${r.room_id}`,
        name: newName.value.trim() || undefined,
        cover: r.cover || undefined,
        // 子平台房间列表已带主播名/标题/在线态，直接播种，避免首屏占位。
        host_name: r.name || undefined,
        room_name: r.title || undefined,
        live_status: r.online ? 'live' : 'offline',
      })
      ok += 1
    } catch {
      fail += 1
    }
  }
  creating.value = false
  showByRooms.value = false
  newUrl.value = ''
  newName.value = ''
  if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  else ui.err('添加失败')
  await store.refreshRooms()
}

/** 打开 BIGO 在线房间弹窗（输入为空时点「添加」）。 */
async function openBigoRooms(): Promise<void> {
  candidateMode.value = 'bigo'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  showByRooms.value = true
  await loadBigoRooms()
}

/** 批量添加 BIGO 房间：URL 用公开房间号拼官网链接。 */
async function addBigoRoomIds(rooms: CandRoom[]): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform: 'bigo',
        url: `https://www.bigo.tv/${r.room_id}`,
        name: rooms.length === 1 ? newName.value.trim() || undefined : undefined,
        cover: r.cover || undefined,
        host_name: r.name || undefined,
        room_name: r.title || undefined,
        live_status: 'live',
      })
      ok += 1
    } catch {
      fail += 1
    }
  }
  creating.value = false
  showByRooms.value = false
  newUrl.value = ''
  newName.value = ''
  if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
  else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
  else ui.err('添加失败')
  await store.refreshRooms()
}

/** 从候选弹窗确认添加（区分鲍鱼房间 / 其它平台 raw 行）。 */
async function addSelected(): Promise<void> {
  if (candidateMode.value === 'raw') {
    const raws = candidateRooms.value.filter((r) => bySelected.value.has(r.room_id))
    if (!raws.length) {
      ui.warn('请选择至少一个')
      return
    }
    creating.value = true
    let ok = 0
    let fail = 0
    for (const r of raws) {
      try {
        await store.createRoom({
          platform: newPlatform.value || undefined,
          url: r.raw!,
          name: raws.length === 1 ? newName.value.trim() || undefined : undefined,
          cover: r.cover || undefined,
          // 探测结果直接播种，列表首次渲染就是主播名/标题/真实在线态，
          // 不用等后台下一轮探测（否则「主播」列先显示房间 id 前 8 位）。
          host_name: r.name && r.name !== r.raw ? r.name : undefined,
          room_name: r.title || undefined,
          live_status: r.error ? undefined : r.live ? 'live' : 'offline',
        })
        ok += 1
      } catch {
        fail += 1
      }
    }
    creating.value = false
    showByRooms.value = false
    newUrl.value = ''
    newName.value = ''
    if (ok && !fail) ui.ok(`已添加 ${ok} 个房间`)
    else if (ok && fail) ui.warn(`成功 ${ok} 个，失败 ${fail} 个`)
    else ui.err('添加失败')
    await store.refreshRooms()
    return
  }
  const picked = byRooms.value.filter((r) => bySelected.value.has(r.room_id))
  if (!picked.length) {
    ui.warn('请选择至少一个主播')
    return
  }
  if (candidateMode.value === 'bigo') {
    await addBigoRoomIds(picked)
    return
  }
  if (candidateMode.value === 'stripchat') {
    await addStripchatRoomIds(picked)
    return
  }
  if (candidateMode.value === 'fc2') {
    await addFc2RoomIds(picked)
    return
  }
  if (candidateMode.value === 'nsfw') {
    await addNsfwRoomIds(picked)
    return
  }
  await addBaoyuRoomIds(picked, candidateMode.value === 'duocai' ? 'duocai' : 'baoyu')
}
/**
 * 封面加载失败过的「房间 + URL」及其重试时间。
 *
 * 不能按房间 id 永久记为失败：后端重启/短暂 502/401 时一次 `@error` 就会把
 * 这个房间的头像钉死成首字母，之后封面 URL 恢复、缓存也命中了，页面仍然
 * 不会再发 `/api/cover` 请求——看起来就是「重启后图片又不加载了」。
 * 这里用 60s 的短冷却：期间不重复打，过期后随列表轮询自然重试。
 */
const brokenCovers = ref<Map<string, number>>(new Map())

function coverKey(id: string | number, raw: string | null | undefined): string {
  return `${id}|${(raw ?? '').trim()}`
}

function markCoverBroken(id: string | number, raw: string | null | undefined): void {
  const next = new Map(brokenCovers.value)
  next.set(coverKey(id, raw), Date.now() + 60_000)
  brokenCovers.value = next
}

/**
 * 本房自己的封面取不到时，改走「同名跨站封面」的房间键。
 *
 * 封面池由多彩（自有 7955 通道取 f20）和鲍鱼（自家网关取外站图）共同写入后端
 * 名字索引；同名主播互相补图。本地已缓存则直接读盘，未缓存才回源一次。
 */
const nameCoverFallback = ref<Set<string>>(new Set())

/** 该房间可展示的封面地址（无封面或冷却中为 `null`）。 */
function coverOf(room: Room): string | null {
  const raw = room.runtime.cover
  const key = coverKey(room.id, raw)
  const name = room.name || room.runtime.host_name
  // 自己那张优先；它加载失败过一次后改用同名兜底（可能是另一个站缓存的图）。
  const own = coverUrl(raw, room.platform)
  const url =
    !own || nameCoverFallback.value.has(key)
      ? coverNameUrl(name, room.platform)
      : own
  if (!url) return null
  const until = brokenCovers.value.get(key)
  if (until && Date.now() < until) return null
  return url
}

/** 房间封面加载失败：先换同名兜底试一次，再失败才进 60s 冷却。 */
function onRoomCoverError(room: Room): void {
  const raw = room.runtime.cover
  const key = coverKey(room.id, raw)
  const name = room.name || room.runtime.host_name
  if (raw && name && !nameCoverFallback.value.has(key)) {
    const next = new Set(nameCoverFallback.value)
    next.add(key)
    nameCoverFallback.value = next
    return
  }
  markCoverBroken(room.id, raw)
}

/// 浏览候选封面的失败重试次数（`coverKey → 次数`）。
///
/// 候选栅格的 `<img>` 原先没有 `@error`：一次半截图/解码失败就会永久停留在
/// 碎图状态。这里最多重试 3 次，每次给 URL 加 `_r=N` 绕过浏览器缓存（封面响应
/// 是长效缓存，坏响应不换 URL 永远拿不回来），仍失败则冷却 60s 后再试。
const browseCoverRetry = ref<Map<string, number>>(new Map())

function browseCover(
  id: string | number,
  raw: string | null | undefined,
  platform?: string | null,
  name?: string | null,
): string | null {
  // 多彩优先用真封面（`duocai-img://`），取不到时按主播名复用另一站缓存的图。
  const key = coverKey(id, raw)
  const own = coverUrl(raw, platform)
  const base =
    !own || nameCoverFallback.value.has(key)
      ? coverNameUrl(name, platform)
      : own
  if (!base) return null
  const until = brokenCovers.value.get(key)
  if (until && Date.now() < until) return null
  const n = browseCoverRetry.value.get(key) ?? 0
  return n ? `${base}${base.includes('?') ? '&' : '?'}_r=${n}` : base
}

function onBrowseCoverError(
  id: string | number,
  raw: string | null | undefined,
  name?: string | null,
): void {
  const key = coverKey(id, raw)
  // 第一次失败先换同名兜底（另一个站可能已经缓存了同名主播的图）。
  if (raw && name && !nameCoverFallback.value.has(key)) {
    const fb = new Set(nameCoverFallback.value)
    fb.add(key)
    nameCoverFallback.value = fb
    return
  }
  const n = (browseCoverRetry.value.get(key) ?? 0) + 1
  const next = new Map(browseCoverRetry.value)
  if (n >= 3) {
    next.delete(key)
    markCoverBroken(id, raw)
  } else {
    next.set(key, n)
  }
  browseCoverRetry.value = next
}

const filteredRooms = computed(() => {
  const f = filterPlatform.value
  return f ? store.rooms.filter((r) => r.platform === f) : store.rooms
})
const pollInterval = computed(() => {
  const rec = (store.settings.recorder ?? {}) as Record<string, unknown>
  const v = rec.interval ?? rec.poll_interval_sec
  return typeof v === 'number' ? v : 20
})
const maxConcurrent = computed(() => {
  const rec = (store.settings.recorder ?? {}) as Record<string, unknown>
  const v = rec.max_concurrent
  return typeof v === 'number' ? v : '-'
})

// ------------------------------------------------------- 录制进度显示

function fmtBytes(n: number): string {
  if (!n) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let v = n
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`
}
function fmtDur(ms: number): string {
  if (!ms || ms < 0) return '0:00'
  const s = Math.floor(ms / 1000)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const ss = s % 60
  const p = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${p(m)}:${p(ss)}` : `${m}:${p(ss)}`
}

/** 正在录制：本次会话已写字节（只显示字节数，状态已由上方「正在录制」表达）。 */
function statusLine2(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (rt.state !== 'Recording' || !rt.recorder) return ''
  return fmtBytes(rt.recorder.bytes || 0)
}
/** 已录制：本次会话录制时长（与参考实现 `已录制 {duration}` 同格式）。 */
function statusLine3(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (rt.state !== 'Recording' || !rt.recorder) return ''
  // 后端每秒因录制进度变化推 `rooms` 增量帧（id+runtime），前端按 id 就地合并
  // 进 runtime，所以这里是纯被动渲染：duration_ms 每秒由后端权威驱动，走秒。
  const ms = rt.recorder.duration_ms || 0
  return '已录制 ' + fmtDur(ms)
}
/** 丢片数（CDN 跳号），0 表示不显示告警。 */
function gapsOf(room: Room): number {
  return store.runtimeOf(room.id).recorder?.gaps ?? 0
}

// ------------------------------------------------------- 动作

async function probeEnabledRooms(): Promise<number> {
  // 刷新按钮不能只拉本地列表：后台定时探测最长要等 30s，用户点「刷新」
  // 期望立刻看到最新在线状态。这里对启用中的房间并发探测（最多 4 个），
  // 录制中的房间已经有实时状态，跳过避免重复打平台。
  const targets = store.rooms.filter((r) => {
    if (!r.enabled) return false
    const st = store.runtimeOf(r.id).state
    return st !== 'Starting' && st !== 'Recording' && st !== 'Stopping'
  })
  if (!targets.length) return 0

  let cursor = 0
  let failed = 0
  const workers = Array.from({ length: Math.min(4, targets.length) }, async () => {
    while (cursor < targets.length) {
      const room = targets[cursor++]
      try {
        await api.probeRoom(room.id)
      } catch {
        failed += 1
      }
    }
  })
  await Promise.all(workers)
  return failed
}

async function refreshAll(): Promise<void> {
  refreshing.value = true
  try {
    const failed = await probeEnabledRooms()
    await store.refreshRooms()
    await store.refreshPlatforms()
    if (failed > 0) ui.warn(`已刷新，${failed} 个房间探测失败`)
    else ui.ok('已刷新')
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    refreshing.value = false
  }
}

async function create(): Promise<void> {
  // 统一流程：点「添加」一律先弹候选确认弹窗，不直接落库。
  if (isAggregator.value) {
    if (!byPlat.value) {
      ui.warn('请先选择子平台或频道')
      return
    }
    // 空输入 → 弹该子平台完整房间列表；有输入 → 按输入匹配候选
    await openCandidateList(newUrl.value.trim() ? 'match' : 'all')
    return
  }
  if (isBigo.value) {
    // 空输入 → 弹该地区 tab 的在线房间列表；有输入 → 按输入行探测候选
    // （保留 raw 探测路径，不强制匹配在线列表）。
    if (!newUrl.value.trim()) {
      await openBigoRooms()
      return
    }
    await openCandidateList('match')
    return
  }
  if (isStripchat.value) {
    // 空输入 → 弹当前分区的在线房间列表；有输入 → 按输入行探测候选。
    if (!newUrl.value.trim()) {
      await openStripchatRooms()
      return
    }
    await openCandidateList('match')
    return
  }
  if (isFc2.value) {
    // 空输入 → 弹当前分区（成人区/普通区）的在线房间列表；有输入 → 探测候选。
    if (!newUrl.value.trim()) {
      await openFc2Rooms()
      return
    }
    await openCandidateList('match')
    return
  }
  // 能力矩阵声明有 room_list 的平台（Chaturbate / Cam4 / CamSoda / Amateur.tv / Pandatv）：
  // 空输入直接拉在线列表。
  if (newPlatformListable.value && !newUrl.value.trim()) {
    await openNsfwRooms(newPlatform.value)
    return
  }
  if (!newUrl.value.trim()) {
    ui.warn('请输入主播或者ID')
    return
  }
  await openCandidateList('match')
}

async function toggle(room: Room, enabled: boolean): Promise<void> {
  try {
    await store.patchRoom(room.id, { enabled })
  } catch (e) {
    ui.err(describeError(e))
  }
}
async function toggleImportant(room: Room): Promise<void> {
  try {
    await store.patchRoom(room.id, { important: !room.important })
  } catch (e) {
    ui.err(describeError(e))
  }
}
async function stop(room: Room): Promise<void> {
  try {
    // 乐观态：点停止立即显示「封装转移中…」，封装转移要多花 1~数秒才推回 SSE。
    setOverride(room.id, 'stopping')
    await store.stopRoom(room.id)
    ui.ok('已请求停止录制')
  } catch (e) {
    delete overrides[room.id]
    ui.err(describeError(e))
  }
}
async function remove(room: Room): Promise<void> {
  const ok = await ui.confirmModal({
    title: '删除房间',
    message: `将从配置中移除「${room.name || room.runtime.host_name || room.live_url}」。\n已录制的会话与成品不会被删除。`,
    confirmText: '删除',
    danger: true,
  })
  if (!ok) return
  try {
    await store.deleteRoom(room.id)
    ui.ok('已删除')
  } catch (e) {
    ui.err(describeError(e))
  }
}

// ------------------------------------------------------- 状态渲染

function isRec(room: Room): boolean {
  return store.runtimeOf(room.id).state === 'Recording'
}
/** 已点停止、后端还没进入 Finalizing：按钮立刻转圈，避免看起来没点上。 */
function isStopping(room: Room): boolean {
  if (overrideOf(room.id) === 'stopping') return true
  return store.runtimeOf(room.id).state === 'Finalizing'
}
function isLive(room: Room): boolean {
  // 只有公开大厅算「在播」；私秀/门票/P2P/群秀走各自的二级样式。
  return showKind(room) === 'lobby'
}
/** 在线二级形态；优先读后端 `online_kind`，旧后端回落到 `live_status`。 */
type ShowKind = 'lobby' | 'private' | 'ticket' | 'point' | 'p2p' | 'group_show' | ''
function showKind(room: Room): ShowKind {
  const rt = store.runtimeOf(room.id)
  const k = String(rt.online_kind ?? '')
  if (
    k === 'lobby' ||
    k === 'private' ||
    k === 'ticket' ||
    k === 'point' ||
    k === 'p2p' ||
    k === 'group_show'
  )
    return k
  const s = rt.live_status
  if (s === 'private') return 'private'
  if (s === 'ticket') return 'ticket'
  if (s === 'p2p') return 'p2p'
  if (s === 'group_show') return 'group_show'
  if (s === 'live') return 'lobby'
  return ''
}
function showLabel(room: Room): string {
  const k = showKind(room)
  if (k === 'private') return '私秀'
  if (k === 'point') return '积分' // 会员/按分钟扣点的积分房（FC2 login_only）
  if (k === 'ticket') return '门票' // 单场买票的门票房
  if (k === 'p2p') return 'P2P'
  if (k === 'group_show') {
    const t = store.runtimeOf(room.id).room_name || ''
    if (t.includes('票务') || /ticket/i.test(t)) return '群秀·门票'
    if (t.includes('计时') || /perminute/i.test(t)) return '群秀·计时'
    return '群秀'
  }
  return ''
}
function statusDotClass(room: Room): string {
  const k = showKind(room)
  if (k === 'private') return 'bg-fuchsia-500'
  if (k === 'point') return 'bg-amber-500'
  if (k === 'ticket') return 'bg-orange-500'
  if (k === 'p2p') return 'bg-indigo-500'
  if (k === 'group_show') return 'bg-cyan-500'
  return ''
}
/** 房间状态：只描述上游直播事实（在线/私秀/离线/需登录…），不掺录制与监控。 */
function statusText(room: Room): string {
  const rt = store.runtimeOf(room.id)
  // 先对账本地乐观态（后端状态已到位就自动清掉），再读 override。
  reconcileOverride(room.id)
  const ov = overrideOf(room.id)
  if (ov === 'checking') return '检查中…'
  // 鉴权错误优先于已播种的 offline：添加房间时若探测失败会被播种成离线，
  // 后续后台探测报 needLogin/AUTH 时不能继续显示「离线」，否则用户会误以为
  // 主播没开播，而实际是 BIGO Cookie 失效、拿不到播放地址。
  const err = rt.last_error
  if (err) {
    const code = String(err.code ?? '').toUpperCase()
    if (
      code === 'AUTH_EXPIRED' ||
      code.includes('AUTH') ||
      String(err.message ?? '').includes('needLogin')
    )
      return '需登录'
    // 探测网络失败/超时：明确显示不可达，并让下面不再落到「检测中…」。
    if (code === 'PROBE_FAILED') return '不可达'
  }
  // 启动后第一轮探测还没回来（后端 live_status 为空 / unknown）：
  // 这是「尚未检测」，不能显示「离线」，否则每次重启都会把在播房间短暂标成离线。
  if (!rt.live_status || rt.live_status === 'unknown') {
    // 探测失败时后端会写入 last_error；不能一直停在「检测中」，
    // 否则 needLogin/鉴权/网络错误看起来像卡死。
    if (err) return '检测失败'
    return '检测中…'
  }
  // 在线二级状态：大厅 / 私秀 / P2P / 群秀，统一「在线·X」口径。
  const kind = showKind(room)
  if (kind === 'lobby') return room.platform === 'stripchat' ? '在线·大厅' : '在线'
  const label = showLabel(room)
  if (label) return `在线·${label}`
  // 非在线状态统一用后端词表（账号不存在是终态，不该显示成普通离线）。
  const meta = liveMeta.value[rt.live_status ?? '']
  if (meta) return meta.label
  return '离线'
}
function statusClass(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (overrideOf(room.id) === 'checking') return 'text-amber-500'
  if (rt.last_error) {
    const code = String(rt.last_error.code ?? '').toUpperCase()
    if (code.includes('AUTH') || String(rt.last_error.message ?? '').includes('needLogin'))
      return 'text-amber-600'
    if (code === 'PROBE_FAILED') return 'text-slate-400'
  }
  if (!rt.live_status || rt.live_status === 'unknown')
    return rt.last_error ? 'text-amber-600' : 'text-amber-500'
  const k = showKind(room)
  if (k === 'private') return 'text-fuchsia-600'
  if (k === 'point') return 'text-amber-600'
  if (k === 'ticket') return 'text-orange-600'
  if (k === 'group_show') return 'text-cyan-600'
  if (k === 'p2p') return 'text-indigo-600'
  if (rt.live_status === 'live') return 'text-green-600'
  const meta = liveMeta.value[rt.live_status ?? '']
  if (meta) return LIVE_COLOR_CLASS[meta.color] ?? 'text-slate-400'
  return 'text-slate-400'
}

// ------------------------------------------------------- 监控状态

/** 是否已开启监控（武装）。旧后端没有 `armed` 字段时按「有录制/连接态」推断。 */
function isMonitored(room: Room): boolean {
  const rt = store.runtimeOf(room.id)
  if (typeof rt.armed === 'boolean') return rt.armed
  const s = rt.state
  return (
    s === 'Recording' ||
    s === 'Starting' ||
    s === 'Resolving' ||
    s === 'Backoff' ||
    s === 'Finalizing'
  )
}
/** 监控状态：正在录制 / 重试中 / 等待开播 / 停止监控 …（与房间状态分开列）。 */
function monitorText(room: Room): string {
  if (!room.enabled) return '未启用'
  reconcileOverride(room.id)
  if (overrideOf(room.id) === 'stopping') return '停止中…'
  const rt = store.runtimeOf(room.id)
  if (rt.state === 'Recording') return '正在录制'
  if (rt.state === 'Finalizing') return '封装中…'
  if (rt.state === 'Starting' || rt.state === 'Resolving') return '连接中…'
  if (rt.state === 'Backoff') return '重试中…'
  if (rt.state === 'Paused') return '已暂停'
  if (rt.state === 'Failed') return '异常'
  if (isMonitored(room)) return '等待开播'
  return '停止监控'
}
function monitorClass(room: Room): string {
  const t = monitorText(room)
  if (!room.enabled) return 'text-slate-400'
  if (t === '正在录制') return 'text-red-600'
  if (t === '重试中…' || t === '封装中…' || t === '停止中…') return 'text-orange-500'
  if (t === '连接中…') return 'text-amber-500'
  if (t === '异常') return 'text-amber-600'
  if (t === '等待开播') return 'text-blue-600'
  return 'text-slate-400'
}
/** `last_error.code` → 易懂中文（原始 code 保留在 title 里便于排查）。 */
const ERR_LABELS: Record<string, string> = {
  offline: '当前离线',
  probe_failed: '探测失败',
  stage_timeout: '探测超时',
  network: '网络异常',
  upstream: '平台接口异常',
  rate_limited: '被平台限流',
  auth_expired: '登录已失效',
  unsupported: '不支持的流格式',
  decrypt_failed: '解密失败',
  download_failed: '下载失败',
  store_failed: '写盘失败',
  not_found: '房间不存在',
  unknown: '未知错误',
}
function errLabel(room: Room): string {
  const e = store.runtimeOf(room.id).last_error
  if (!e) return ''
  const code = String(e.code ?? '').toLowerCase()
  if (ERR_LABELS[code]) return ERR_LABELS[code]
  if (code.startsWith('agora')) return '收流服务异常'
  if (code.startsWith('bigo')) return 'BIGO 接口异常'
  if (String(e.message ?? '').includes('needLogin')) return '需要登录'
  return '探测异常'
}
/** 操作列按钮 = 监控开关：开着就立即停录，关着就立即尝试开录（离线则等开播自动录）。 */
async function toggleMonitor(room: Room): Promise<void> {
  if (isMonitored(room)) {
    await stop(room)
    return
  }
  try {
    // `start` 而不是 `arm`：用户点「监控」的意图是立刻开录，不能等下一轮探测。
    // 后端会武装 + 立即探测/解析/进房；离线时保留武装，开播后自动录。
    await store.startRoom(room.id)
    const live = showKind(room) !== ''
    ui.ok(
      live
        ? `已开始监控：${room.name || room.live_url}`
        : `已开启监控：等待「${room.name || room.live_url}」开播`,
    )
  } catch (e) {
    ui.err(describeError(e))
  }
}

// ------------------------------------------------------- 定时兜底刷新

let refreshTimer: ReturnType<typeof setInterval> | null = null

onMounted(async () => {
  api
    .liveStatuses()
    .then((r) => {
      liveMeta.value = Object.fromEntries(r.items.map((i) => [i.value, i]))
    })
    .catch(() => {
      // 词表拿不到就退回「离线」兜底，不阻塞主流程。
    })
  // 直接落在本页时首屏 refreshAll 可能还没回来；平台/房间没拉到，下拉就是
  // 「无可选项」。这里兜底补一次，再选默认平台。
  if (!store.platforms.length) await store.refreshPlatforms().catch(() => {})
  if (!store.rooms.length) await store.refreshRooms().catch(() => {})
  // 默认选中第一个可用平台（抖音优先），因为平台下拉不再有「自动识别」空选项。
  if (!newPlatform.value && store.platforms.length) {
    const first = platformOptions.value[0]
    if (first) newPlatform.value = first.value
  }
  // 实时进度靠后端每秒采样 + SSE `rooms` 帧（store 收到帧会 refreshRooms）。
  // 这里只做断线时的兜底，不参与「正在录制/已录制」的正常刷新。
  refreshTimer = setInterval(() => {
    void store.refreshRooms().catch(() => {})
  }, 15000)
})
onBeforeUnmount(() => {
  if (refreshTimer) clearInterval(refreshTimer)
})
</script>

<template>
  <div>
    <!-- 添加表单 -->
    <form class="bg-white border border-slate-200 rounded-xl p-4 mb-4 shadow-sm" @submit.prevent="create">
      <div class="flex gap-3 items-center flex-wrap">
        <SelDropdown v-model="newCategory" :options="categoryOptions" class="w-24 shrink-0" />
        <SelDropdown v-model="newPlatform" :options="platformOptions" class="w-40 shrink-0" />

        <!-- 聚合平台（鲍鱼 / 多彩）：子平台二级下拉 + 输入框 + 备注 + 添加 -->
        <template v-if="isAggregator">
          <!-- 鲍鱼为子平台，多彩为真人频道；统一由后端能力矩阵下发。 -->
          <SelDropdown
            v-model="byPlat"
            :options="byPlatOptions"
            placeholder="选择子平台/频道"
            class="w-48 shrink-0"
          />
          <input
            v-model="newUrl"
            type="text"
            placeholder="输入房间ID或主播名，每行一个，支持批量；留空点添加则弹房间列表"
            class="flex-1 min-w-[240px] px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
          />
          <input
            v-model="newName"
            type="text"
            placeholder="备注名（可选）"
            class="w-36 px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
          />
          <button
            type="submit"
            :disabled="creating"
            class="px-5 py-2 rounded-lg bg-blue-600 text-white text-sm font-semibold hover:bg-blue-700 disabled:opacity-50 shrink-0"
          >
            {{ creating ? '添加中…' : '添加' }}
          </button>
        </template>

        <!-- 其它平台：分类下拉（后端 room_tabs / room_tab_groups 下发）+ 输入框 + 备注 + 添加 -->
        <template v-else>
          <!-- 两级分类（BIGO）：先选大洲，再选国家/地区。 -->
          <SelDropdown
            v-if="newPlatformTabGroups.length"
            v-model="newTabGroup"
            :options="newTabGroupOptions"
            class="w-28 shrink-0"
          />
          <SelDropdown
            v-if="newPlatformTabs.length > 1"
            v-model="newTab"
            :options="newPlatformTabs"
            class="w-28 shrink-0"
          />
          <input
            v-model="newUrl"
            type="text"
            :placeholder="
              newPlatformListable
                ? '输入主播ID或直播间链接，每行一个，支持批量；留空点添加则弹 ' +
                  platformName(newPlatform) +
                  ' 在线房间列表'
                : '输入主播ID或直播间链接，每行一个，支持批量（如抖音房间号 60829777）'
            "
            class="flex-1 min-w-[240px] px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
          />
          <input
            v-model="newName"
            type="text"
            placeholder="备注名（可选）"
            class="w-36 px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
          />
          <button
            type="submit"
            :disabled="creating"
            class="px-5 py-2 rounded-lg bg-blue-600 text-white text-sm font-semibold hover:bg-blue-700 disabled:opacity-50 shrink-0"
          >
            {{ creating ? '添加中…' : '添加' }}
          </button>
        </template>
      </div>
    </form>

    <!-- 列表 -->
    <div class="bg-white border border-slate-200 rounded-xl shadow-sm overflow-hidden">
      <!-- 工具栏 -->
      <div class="flex items-center gap-3 px-4 py-3 border-b border-slate-100 flex-wrap">
        <SelDropdown v-model="filterPlatform" :options="filterOptions" class="w-40 shrink-0" />
        <span class="text-sm text-slate-500">共 <b class="text-slate-800">{{ filteredRooms.length }}</b> 个房间</span>
        <div class="ml-auto flex items-center gap-3">
          <span class="text-xs text-slate-400">每 {{ pollInterval }}s 轮询 · 并发上限 {{ maxConcurrent }}</span>
          <button
            type="button"
            class="inline-flex items-center gap-1.5 rounded-lg bg-blue-600 px-3.5 py-1.5 text-xs font-medium text-white shadow-sm transition-all duration-150 hover:bg-blue-700 active:scale-[.97] focus:outline-none focus-visible:ring-2 focus-visible:ring-blue-300 disabled:cursor-not-allowed disabled:opacity-50"
            :disabled="refreshing"
            @click="refreshAll"
          >
            <span v-if="refreshing" class="inline-block animate-spin">⟳</span>
            {{ refreshing ? '探测中' : '刷新状态' }}
          </button>
        </div>
      </div>

      <table class="w-full text-sm">
        <thead class="bg-slate-50 text-slate-500">
          <tr>
            <th class="px-4 py-2.5 font-medium text-center">启用</th>
            <th class="px-4 py-2.5 font-medium text-left">主播</th>
            <th class="px-4 py-2.5 font-medium text-left">直播间</th>
            <th class="px-4 py-2.5 font-medium text-center">平台</th>
            <th class="px-4 py-2.5 font-medium text-center">房间状态</th>
            <th class="px-4 py-2.5 font-medium text-center">监控状态</th>
            <th class="px-4 py-2.5 font-medium text-center">已录制</th>
            <th class="px-4 py-2.5 font-medium text-center">操作</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="room in filteredRooms"
            :key="room.id"
            class="border-t border-slate-100 hover:bg-slate-50/60 transition-colors"
          >
            <!-- 启用 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <SwToggle :model-value="room.enabled" @update:model-value="(v) => toggle(room, v)" />
            </td>
            <!-- 主播 -->
            <td class="px-4 py-2.5">
              <div class="flex items-center gap-2">
                <img
                  v-if="coverOf(room)"
                  :src="coverOf(room) ?? ''"
                  alt=""
                  class="w-7 h-7 rounded-md object-cover bg-slate-100 shrink-0"
                  referrerpolicy="no-referrer"
                  @error="onRoomCoverError(room)"
                />
                <span
                  v-else
                  class="w-7 h-7 rounded-md bg-slate-100 text-slate-400 text-[11px] font-semibold flex items-center justify-center shrink-0"
                >
                  {{ (room.name || room.runtime.host_name || '?').slice(0, 1) }}
                </span>
                <a
                  :href="room.live_url"
                  target="_blank"
                  rel="noreferrer"
                  class="font-medium text-slate-800 hover:text-blue-600 truncate max-w-[160px] block"
                  :title="room.name || room.runtime.host_name || room.live_url"
                >
                  {{ room.name || room.runtime.host_name || room.id.slice(0, 8) }}
                </a>
                <!-- 最近一次探测失败的易懂提示（原始 code 放 title，便于排查） -->
                <span
                  v-if="errLabel(room)"
                  class="text-[11px] text-red-500 shrink-0"
                  :title="`${room.runtime.last_error?.code ?? ''} ${room.runtime.last_error?.message ?? ''}`"
                >
                  {{ errLabel(room) }}
                </span>
              </div>
            </td>
            <!-- 直播间标题：探测拿到标题前别直接甩 URL（首屏闪一串链接），
                 空态显示「检测中…」，完整 URL 留在悬浮提示里便于核对。 -->
            <td
              class="px-4 py-2.5 text-slate-600 max-w-[280px] truncate"
              :title="room.runtime.room_name || room.live_url"
            >
              <span v-if="room.runtime.room_name">{{ room.runtime.room_name }}</span>
              <span v-else class="text-slate-400">检测中…</span>
            </td>
            <!-- 平台 -->
            <td class="px-4 py-2.5 text-center">
              <span class="inline-block px-2 py-0.5 rounded border border-slate-200 text-xs text-slate-500">
                {{ roomPlatformLabel(room) }}
              </span>
            </td>
            <!-- 房间状态：上游直播事实（在线/私秀/离线/需登录…） -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span class="text-xs font-medium inline-flex items-center gap-1.5" :class="statusClass(room)">
                <span v-if="isLive(room)" class="w-1.5 h-1.5 rounded-full bg-green-500"></span>
                <span v-else-if="showKind(room)" class="w-1.5 h-1.5 rounded-full" :class="statusDotClass(room)"></span>
                {{ statusText(room) }}
              </span>
            </td>
            <!-- 监控状态：正在录制 / 重试中 / 等待开播 / 停止监控（录制字节挂在下面）。
                 两行内容用 py-1 + leading-4/leading-3 压到与单行单元格同高（36px），
                 避免出现字节那行时把整行表格撑高。 -->
            <td class="px-4 py-1 text-center align-middle whitespace-nowrap">
              <div class="inline-flex items-center gap-1.5 leading-4">
                <span class="text-xs font-medium" :class="monitorClass(room)">{{ monitorText(room) }}</span>
                <span
                  v-if="isRec(room) && gapsOf(room) > 0"
                  class="text-[11px] text-amber-500 font-mono"
                  :title="`已丢 ${gapsOf(room)} 片（CDN 跳号）`"
                >
                  ⚠{{ gapsOf(room) }}片
                </span>
              </div>
              <div
                v-if="isRec(room) && statusLine2(room)"
                class="text-[11px] font-mono leading-3 text-red-400/80"
              >
                {{ statusLine2(room) }}
              </div>
            </td>
            <!-- 已录制：本次会话录制时长 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span v-if="statusLine3(room)" class="text-xs font-mono text-red-400/80">{{ statusLine3(room) }}</span>
              <span v-else class="text-xs text-slate-300">-</span>
            </td>
            <!-- 操作 -->
            <td class="px-4 py-2.5 text-center whitespace-nowrap">
              <button
                :title="room.important ? '重要（点击取消）' : '标记为重要'"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md align-middle transition-colors"
                :class="
                  room.important
                    ? 'text-amber-400 hover:bg-amber-50'
                    : 'text-slate-300 hover:text-amber-300 hover:bg-amber-50'
                "
                @click="toggleImportant(room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" :fill="room.important ? 'currentColor' : 'none'" stroke="currentColor" stroke-width="1.6">
                  <path d="M12 3.2l2.8 5.7 6.3.9-4.6 4.4 1.1 6.2-5.6-3-5.6 3 1.1-6.2L3 9.8l6.2-.9z" stroke-linejoin="round" />
                </svg>
              </button>
              <button
                v-if="isStopping(room)"
                title="封装转移中…"
                disabled
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-orange-500 cursor-default align-middle"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4 animate-spin" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round">
                  <path d="M21 12a9 9 0 1 1-6.2-8.56" />
                </svg>
              </button>
              <button
                v-else
                :disabled="!room.enabled"
                :title="
                  !room.enabled
                    ? '请先开启「启用」'
                    : isMonitored(room)
                      ? '停止监控：立即结束当前录制'
                      : '开启监控：立即尝试录制，之后开播自动录'
                "
                class="inline-flex items-center justify-center w-7 h-7 rounded-md align-middle transition-colors"
                :class="
                  !room.enabled
                    ? 'text-slate-300 cursor-not-allowed'
                    : isMonitored(room)
                      ? 'text-red-600 bg-red-50 hover:bg-red-100'
                      : 'text-emerald-700 bg-emerald-50 hover:bg-emerald-100'
                "
                @click="toggleMonitor(room)"
              >
                <!-- 监控开关：图形随状态切换（■ 停止 / ▶ 监控），点击即有明确形态变化 -->
                <svg v-if="isMonitored(room)" viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor">
                  <rect x="6" y="6" width="12" height="12" rx="1.5" />
                </svg>
                <svg v-else viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor">
                  <path d="M8 5.4v13.2a1 1 0 0 0 1.53.85l10.2-6.6a1 1 0 0 0 0-1.7L9.53 4.55A1 1 0 0 0 8 5.4z" />
                </svg>
              </button>
              <button
                title="删除"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-slate-400 hover:text-red-600 hover:bg-red-50 align-middle ml-1"
                @click="remove(room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6" />
                </svg>
              </button>
            </td>
          </tr>
        </tbody>
      </table>
      <div v-if="!filteredRooms.length" class="py-16 text-center text-slate-400 text-sm">
        {{ store.rooms.length ? '该平台下暂无房间' : '还没有房间，先添加一个直播间' }}
      </div>
    </div>

    <!-- 候选确认弹窗（鲍鱼房间网格 / 其它平台输入行） -->
    <transition name="fade">
      <div
        v-if="showByRooms"
        class="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4"
        @click.self="showByRooms = false"
      >
        <div class="bg-white rounded-xl shadow-2xl w-full max-w-4xl max-h-[85vh] flex flex-col overflow-hidden">
          <!-- 头部 -->
          <div class="flex items-center gap-3 px-5 py-3.5 border-b border-slate-100">
            <h3 class="text-base font-semibold text-slate-800">确认添加候选</h3>
            <span class="text-xs text-slate-400">
              {{
                candidateMode === 'raw'
                  ? '待添加 ' + candidateRooms.length + ' 个'
                  : candidateMode === 'bigo'
                    ? 'BIGO 在线房间 · 共 ' + byRooms.length + ' 个'
                    : candidateMode === 'stripchat'
                      ? 'Stripchat 在线房间 · 已加载 ' + byRooms.length + ' / ' + stripTotal + ' 个'
                      : candidateMode === 'fc2'
                        ? 'FC2 在线房间 · 已加载 ' + byRooms.length + ' / ' + fc2Total + ' 个'
                        : candidateMode === 'nsfw'
                          ? nsfwPlatformName + ' 在线房间 · 已加载 ' + byRooms.length + ' / ' + nsfwTotal + ' 个'
                          : '子平台房间 · 共 ' + byRooms.length + ' 个'
              }}
            </span>
            <button
              class="ml-auto text-slate-400 hover:text-slate-600 text-lg leading-none"
              @click="showByRooms = false"
            >
              ✕
            </button>
          </div>
          <!-- 搜索 -->
          <div v-if="candidateMode !== 'raw'" class="px-5 py-3 border-b border-slate-100 flex items-center gap-3">
            <input
              v-model="bySearch"
              type="text"
              placeholder="搜索主播名字…"
              class="flex-1 px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              @input="onBySearch"
            />
            <button class="text-sm text-blue-600 hover:underline shrink-0" @click="toggleBySelAll">
              {{ bySelected.size === byRooms.length && byRooms.length ? '取消全选' : '全选' }}
            </button>
          </div>
          <!-- 列表 -->
          <div class="flex-1 overflow-auto px-5 py-3">
            <!-- 其它平台：输入行候选 -->
            <div v-if="candidateMode === 'raw'">
              <div v-if="!candidateRooms.length" class="py-12 text-center text-slate-400 text-sm">没有候选</div>
              <div v-else class="space-y-1.5">
                <div
                  v-for="r in candidateRooms"
                  :key="r.room_id"
                  class="flex items-center gap-3 px-3 py-2 rounded-lg border cursor-pointer"
                  :class="bySelected.has(r.room_id) ? 'border-blue-500 bg-blue-50/40' : 'border-slate-200 hover:bg-slate-50'"
                  @click="toggleBySel(r.room_id)"
                >
                  <div class="w-9 h-9 rounded overflow-hidden bg-slate-100 shrink-0">
                    <img
                      v-if="browseCover(r.room_id, r.cover, candidatePlatform, r.name)"
                      :src="browseCover(r.room_id, r.cover, candidatePlatform, r.name) ?? ''"
                      class="w-full h-full object-cover"
                      loading="lazy"
                      @error="onBrowseCoverError(r.room_id, r.cover, r.name)"
                    />
                    <div v-else class="w-full h-full flex items-center justify-center text-slate-300 text-xs">👤</div>
                  </div>
                  <div class="min-w-0 flex-1">
                    <div class="text-sm text-slate-800 truncate">
                      {{ r.name }} <span class="text-xs text-slate-400">· {{ r.raw }}</span>
                    </div>
                    <div class="text-xs text-slate-400 truncate">{{ r.title || '—' }}</div>
                  </div>
                  <span v-if="r.probing" class="text-xs text-slate-400 shrink-0">解析中…</span>
                  <span v-else-if="r.error" class="text-xs text-amber-500 shrink-0" :title="r.error">未解析</span>
                  <span v-else-if="r.live" class="text-xs text-green-600 shrink-0">在播</span>
                  <span v-else class="text-xs text-slate-400 shrink-0">离线</span>
                </div>
              </div>
            </div>
            <!-- 鲍鱼：房间卡片网格 -->
            <div v-else>
              <div v-if="byRoomsLoading" class="py-12 text-center text-slate-400 text-sm">加载中…</div>
              <div v-else-if="!byRooms.length" class="py-12 text-center text-slate-400 text-sm">没有找到主播</div>
              <div v-else class="grid grid-cols-3 sm:grid-cols-4 md:grid-cols-5 lg:grid-cols-6 gap-2">
                <div
                  v-for="r in byRooms"
                  :key="r.room_id"
                  class="relative rounded-lg border overflow-hidden cursor-pointer transition-all group"
                  :class="bySelected.has(r.room_id) ? 'border-blue-500 ring-2 ring-blue-200' : 'border-slate-200 hover:border-slate-300'"
                  @click="toggleBySel(r.room_id)"
                >
                  <div class="aspect-[4/5] bg-slate-100 overflow-hidden relative">
                    <img
                      v-if="browseCover(r.room_id, r.cover, candidatePlatform, r.name)"
                      :src="browseCover(r.room_id, r.cover, candidatePlatform, r.name) ?? ''"
                      class="w-full h-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
                      loading="lazy"
                      @error="onBrowseCoverError(r.room_id, r.cover, r.name)"
                    />
                    <div v-else class="w-full h-full flex items-center justify-center text-slate-300 text-xl">👤</div>
                    <!-- 信息叠加在封面底部：黑色渐变保证白字可读 -->
                    <div class="absolute inset-x-0 bottom-0 px-1.5 pb-1.5 pt-8 bg-gradient-to-t from-black/80 via-black/40 to-transparent">
                      <div class="text-[11px] font-medium text-white truncate drop-shadow-sm">{{ r.name }}</div>
                      <div class="mt-0.5 text-[10px] text-white/75 flex items-center gap-1 min-w-0">
                        <span v-if="r.city" class="truncate max-w-[72px]" :title="r.city">{{ r.city }}</span>
                        <span v-if="r.channels && r.channels.length > 1" class="shrink-0" :title="r.channels.join(' / ')">
                          {{ r.channels.length }}频道
                        </span>
                      </div>
                    </div>
                  </div>
                  <div class="absolute top-1 left-1 flex flex-col items-start gap-1">
                    <span v-if="r.online" class="px-1 py-0.5 rounded bg-green-500/95 text-white text-[9px] font-medium shadow-sm">在线</span>
                    <span
                      v-if="r.paid"
                      class="px-1 py-0.5 rounded bg-amber-500/95 text-white text-[9px] font-medium tabular-nums shadow-sm"
                      title="付费房"
                    >
                      {{ r.price }}{{ r.pay_unit === 'minute' ? '鑽/分' : r.pay_unit === 'session' ? '鑽/場' : '鑽' }}
                    </span>
                  </div>
                  <div class="absolute top-1 right-1 flex flex-col items-end gap-1">
                    <div class="flex items-center gap-1">
                      <span
                        v-if="bySelected.has(r.room_id)"
                        class="w-4 h-4 rounded-full bg-blue-600 text-white flex items-center justify-center text-[10px] shadow-sm"
                      >
                        ✓
                      </span>
                      <span class="px-1 py-0.5 rounded bg-black/55 backdrop-blur-sm text-white text-[9px] font-medium tabular-nums shadow-sm">
                        人气 {{ r.viewers }}
                      </span>
                    </div>
                    <span
                      v-if="r.in_pk"
                      class="px-1 py-0.5 rounded bg-rose-500/95 text-white text-[9px] font-bold shadow-sm"
                      :title="r.pk_id ? `PK 场次 ${r.pk_id}` : 'PK 中'"
                    >
                      PK
                    </span>
                  </div>
                </div>
              </div>
            </div>
            <div
              v-if="candidateMode === 'stripchat' && byRooms.length < stripTotal"
              class="pt-3 flex justify-center"
            >
              <button
                :disabled="byRoomsLoading"
                class="px-4 py-1.5 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50 disabled:opacity-50"
                @click="loadStripchatRooms(true)"
              >
                {{ byRoomsLoading ? '加载中…' : `加载更多（${byRooms.length}/${stripTotal}）` }}
              </button>
            </div>
            <div
              v-if="candidateMode === 'fc2' && byRooms.length < fc2Total"
              class="pt-3 flex justify-center"
            >
              <button
                :disabled="byRoomsLoading"
                class="px-4 py-1.5 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50 disabled:opacity-50"
                @click="loadFc2Rooms(true)"
              >
                {{ byRoomsLoading ? '加载中…' : `加载更多（${byRooms.length}/${fc2Total}）` }}
              </button>
            </div>
            <div
              v-if="candidateMode === 'nsfw' && byRooms.length < nsfwTotal"
              class="pt-3 flex justify-center"
            >
              <button
                :disabled="byRoomsLoading"
                class="px-4 py-1.5 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50 disabled:opacity-50"
                @click="loadNsfwRooms(true)"
              >
                {{ byRoomsLoading ? '加载中…' : `加载更多（${byRooms.length}/${nsfwTotal}）` }}
              </button>
            </div>
          </div>
          <!-- 底部 -->
          <div class="px-5 py-3 border-t border-slate-100 flex items-center gap-3">
            <span class="text-sm text-slate-500">已选 <b class="text-blue-600">{{ bySelected.size }}</b> 个</span>
            <button
              class="ml-auto px-4 py-2 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50"
              @click="showByRooms = false"
            >
              取消
            </button>
            <button
              :disabled="creating || !bySelected.size"
              class="px-5 py-2 rounded-lg bg-blue-600 text-white text-sm font-semibold hover:bg-blue-700 disabled:opacity-50"
              @click="addSelected"
            >
              {{ creating ? '添加中…' : '添加到监控' }}
            </button>
          </div>
        </div>
      </div>
    </transition>
  </div>
</template>
