<!-- 主页面 1：监控列表（结构与 girlscam 的 MonitorView 一致）。
     顶部添加表单（平台 + 多行批量地址 + 添加）→ 列表卡（平台筛选 + 计数 +
     轮询提示 + 刷新）→ 8 列表格：启用 / 主播 / 直播间 / 平台 / 状态 /
     正在录制 / 已录制 / 操作。
     平台凭据 / 域 Profile / 录制节奏 / 网络 / 落盘 / 后处理全部收进「系统设置」。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useAppStore } from '../stores/app'
import { api } from '../api/client'
import { coverUrl } from '../api/cover'
import SelDropdown from '../components/SelDropdown.vue'
import SwToggle from '../components/SwToggle.vue'
import { describeError, ui } from '../stores/ui'
import type { Room } from '../api/types'

const store = useAppStore()

const newUrl = ref('')
const newPlatform = ref('')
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
 * 抖音 → Stripchat → 鲍鱼盒子 → BIGO → 通用直链（通用必须永远在最后）。
 * 收流通道（`kind: 'transport'`，目前是 Agora）没有房间号，选它没意义——
 * 贴一条 `agora://` 链接，`detect_platform` 会自动识别。
 */
const PLATFORM_ORDER = ['douyin', 'stripchat', 'fc2', 'baoyu', 'bigo', 'generic']
function orderByPlatform<T extends { id: string }>(arr: T[]): T[] {
  const rank = (id: string) => {
    const i = PLATFORM_ORDER.indexOf(id)
    return i < 0 ? PLATFORM_ORDER.length : i
  }
  return arr.slice().sort((a, b) => rank(a.id) - rank(b.id))
}
const platformOptions = computed(() =>
  orderByPlatform(store.platforms.filter((p) => (p.kind ?? 'platform') === 'platform')).map((p) => ({
    value: p.id,
    label: p.name || p.id,
  })),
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
const baoyuPlatNames = ref<Map<number, string>>(new Map())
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
const byPlats = ref<{ id: number; name: string; channel: string; room_count: number }[]>([])
const byPlat = ref<string>('')
const byPlatOptions = computed(() =>
  byPlats.value.map((p) => ({ value: String(p.id), label: `${p.name}（${p.room_count}）` })),
)
async function loadByPlats(): Promise<void> {
  if (byPlats.value.length) return
  try {
    const d = await api.baoyuPlatforms()
    byPlats.value = (d.platforms ?? []).map((p) => ({
      id: p.id,
      name: p.name,
      channel: p.channel,
      room_count: p.room_count,
    }))
  } catch (e) {
    ui.err(describeError(e))
  }
}
watch(newPlatform, (v) => {
  if (v === 'baoyu') void loadByPlats()
  else byPlat.value = ''
})

// ------------------------------------------------- BIGO 地区分类 + 在线房间弹窗
// BIGO 房间号全局唯一，不需要子平台；但官网列表按地区分 tab，选错地区会
// 看到「在线房间很少」，所以把 tab 放在输入框前，只在平台选 BIGO 时显示。
const isBigo = computed(() => newPlatform.value === 'bigo')
const isStripchat = computed(() => newPlatform.value === 'stripchat')
const isFc2 = computed(() => newPlatform.value === 'fc2')

// Stripchat 首页四分区（对齐平台 `/api/front/models` 的 primaryTag）。
const STRIPCHAT_TABS = [
  { value: 'girls', label: '女生' },
  { value: 'couples', label: '情侣' },
  { value: 'trans', label: '跨性别' },
  { value: 'guys', label: '男生' },
]

// FC2 两个列表接口：成人区（`/adult/contents/allchannellist.php`）与全站普通区。
const FC2_TABS = [
  { value: 'adult', label: '成人区' },
  { value: 'all', label: '普通区' },
]

// BIGO 官网 `/OInterface/getRegionList` 的完整地区分类：按大洲分组，再选国家/地区。
// 首页只展示 9 个热门地区，但接口支持全部 90+ 个（香港/台湾/越南都在内）。
const BIGO_REGIONS: Record<string, { label: string; regions: { value: string; label: string }[] }> = {
  ALL: { label: '全部地区', regions: [{ value: 'ALL', label: '全部' }] },
  AS: {
    label: '亚洲',
    regions: [
      { value: 'IN', label: '印度' },
      { value: 'ID', label: '印尼' },
      { value: 'VN', label: '越南' },
      { value: 'TH', label: '泰国' },
      { value: 'SA', label: '沙特' },
      { value: 'MY', label: '马来西亚' },
      { value: 'PH', label: '菲律宾' },
      { value: 'PK', label: '巴基斯坦' },
      { value: 'IQ', label: '伊拉克' },
      { value: 'KH', label: '柬埔寨' },
      { value: 'BD', label: '孟加拉' },
      { value: 'CN', label: '中国' },
      { value: 'TW', label: '台湾' },
      { value: 'KW', label: '科威特' },
      { value: 'KR', label: '韩国' },
      { value: 'KZ', label: '哈萨克斯坦' },
      { value: 'NP', label: '尼泊尔' },
      { value: 'AE', label: '阿联酋' },
      { value: 'TR', label: '土耳其' },
      { value: 'JP', label: '日本' },
      { value: 'SG', label: '新加坡' },
      { value: 'HK', label: '香港' },
      { value: 'QA', label: '卡塔尔' },
      { value: 'LA', label: '老挝' },
      { value: 'JO', label: '约旦' },
      { value: 'OM', label: '阿曼' },
      { value: 'KG', label: '吉尔吉斯斯坦' },
      { value: 'BN', label: '文莱' },
      { value: 'LB', label: '黎巴嫩' },
      { value: 'BH', label: '巴林' },
      { value: 'IR', label: '伊朗' },
      { value: 'PS', label: '巴勒斯坦' },
      { value: 'AZ', label: '阿塞拜疆' },
      { value: 'IL', label: '以色列' },
      { value: 'CY', label: '塞浦路斯' },
      { value: 'AM', label: '亚美尼亚' },
      { value: 'AF', label: '阿富汗' },
      { value: 'MO', label: '澳门' },
      { value: 'GE', label: '格鲁吉亚' },
      { value: 'LK', label: '斯里兰卡' },
      { value: 'YE', label: '也门' },
      { value: 'UZ', label: '乌兹别克斯坦' },
      { value: 'TJ', label: '塔吉克斯坦' },
      { value: 'MV', label: '马尔代夫' },
      { value: 'MM', label: '缅甸' },
    ],
  },
  AM: {
    label: '美洲',
    regions: [
      { value: 'US', label: '美国' },
      { value: 'BR', label: '巴西' },
      { value: 'MX', label: '墨西哥' },
      { value: 'CA', label: '加拿大' },
      { value: 'AR', label: '阿根廷' },
      { value: 'CO', label: '哥伦比亚' },
      { value: 'PE', label: '秘鲁' },
      { value: 'EC', label: '厄瓜多尔' },
      { value: 'CL', label: '智利' },
      { value: 'BO', label: '玻利维亚' },
      { value: 'NI', label: '尼加拉瓜' },
      { value: 'DO', label: '多米尼加' },
      { value: 'GT', label: '危地马拉' },
      { value: 'CR', label: '哥斯达黎加' },
      { value: 'PA', label: '巴拿马' },
      { value: 'PR', label: '波多黎各' },
      { value: 'VE', label: '委内瑞拉' },
    ],
  },
  EU: {
    label: '欧洲',
    regions: [
      { value: 'RU', label: '俄罗斯' },
      { value: 'DE', label: '德国' },
      { value: 'GB', label: '英国' },
      { value: 'FR', label: '法国' },
      { value: 'RO', label: '罗马尼亚' },
      { value: 'BY', label: '白俄罗斯' },
      { value: 'UA', label: '乌克兰' },
      { value: 'SE', label: '瑞典' },
      { value: 'IT', label: '意大利' },
      { value: 'ES', label: '西班牙' },
      { value: 'PT', label: '葡萄牙' },
      { value: 'NL', label: '荷兰' },
      { value: 'GR', label: '希腊' },
      { value: 'CH', label: '瑞士' },
      { value: 'AT', label: '奥地利' },
      { value: 'NO', label: '挪威' },
      { value: 'BE', label: '比利时' },
      { value: 'IE', label: '爱尔兰' },
      { value: 'FI', label: '芬兰' },
      { value: 'BG', label: '保加利亚' },
    ],
  },
  AF: {
    label: '非洲',
    regions: [
      { value: 'EG', label: '埃及' },
      { value: 'MA', label: '摩洛哥' },
      { value: 'DZ', label: '阿尔及利亚' },
      { value: 'LY', label: '利比亚' },
      { value: 'TN', label: '突尼斯' },
      { value: 'SD', label: '苏丹' },
      { value: 'CI', label: '科特迪瓦' },
    ],
  },
  OC: {
    label: '大洋洲',
    regions: [
      { value: 'AU', label: '澳大利亚' },
      { value: 'NZ', label: '新西兰' },
    ],
  },
}

const bigoContinent = ref('ALL')
const bigoContinentOptions = Object.entries(BIGO_REGIONS).map(([value, g]) => ({
  value,
  label: g.label,
}))
const bigoTab = ref('ALL')
const bigoTabOptions = computed(() => BIGO_REGIONS[bigoContinent.value]?.regions ?? [])
watch(bigoContinent, () => {
  const first = bigoTabOptions.value[0]?.value
  if (first) bigoTab.value = first
})

interface CandRoom {
  room_id: number
  name: string
  title: string
  cover: string
  online: boolean
  viewers: number
  raw?: string
  probing?: boolean
  live?: boolean
  error?: string
}

const showByRooms = ref(false)
const byRooms = ref<CandRoom[]>([])
const byRoomsLoading = ref(false)
const bySearch = ref('')
const bySelected = ref<Set<number>>(new Set())
const candidateMode = ref<'baoyu' | 'bigo' | 'stripchat' | 'fc2' | 'raw'>('baoyu')
const candidateRooms = ref<CandRoom[]>([])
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
  if (!byPlat.value) {
    ui.warn('请先选择子平台')
    return
  }
  byRoomsLoading.value = true
  try {
    const d = await api.baoyuRooms(Number(byPlat.value), bySearch.value)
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
    const d = await api.bigoRooms(bigoTab.value, bySearch.value)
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
// BIGO 切换地区（弹窗打开时）同样要重拉：不同 tab 的房间集合完全不同，
// 不重载会让用户以为「切了地区列表没变」。
watch(bigoTab, () => {
  if (!showByRooms.value || candidateMode.value !== 'bigo') return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  void loadBigoRooms()
})
// ------------------------------------------------- Stripchat 分区 + 在线房间
const stripTab = ref('girls')
/** 上游报告的总条数，用于「加载更多」。 */
const stripTotal = ref(0)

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
    const offset = append ? byRooms.value.length : 0
    const d = await api.stripchatRooms(stripTab.value, bySearch.value, 99, offset)
    stripTotal.value = d.total ?? 0
    const mapped = (d.rooms ?? []).map(stripToCand)
    byRooms.value = append ? [...byRooms.value, ...mapped] : mapped
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

// 切分区（弹窗打开时）重拉：四个分区房间集合完全不同。
watch(stripTab, () => {
  if (!showByRooms.value || candidateMode.value !== 'stripchat') return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  void loadStripchatRooms()
})

/** 打开 Stripchat 在线房间弹窗。 */
async function openStripchatRooms(): Promise<void> {
  candidateMode.value = 'stripchat'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  stripTotal.value = 0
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
const fc2Tab = ref('adult')
const fc2Total = ref(0)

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
    const offset = append ? byRooms.value.length : 0
    const d = await api.fc2Rooms(fc2Tab.value, bySearch.value, 120, offset)
    fc2Total.value = d.total ?? 0
    const mapped = (d.rooms ?? []).map(fc2ToCand)
    byRooms.value = append ? [...byRooms.value, ...mapped] : mapped
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    byRoomsLoading.value = false
  }
}

// 切分区（弹窗打开时）重拉：成人区与普通区是两套完全不同的上游接口。
watch(fc2Tab, () => {
  if (!showByRooms.value || candidateMode.value !== 'fc2') return
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  void loadFc2Rooms()
})

/** 打开 FC2 在线房间弹窗。 */
async function openFc2Rooms(): Promise<void> {
  candidateMode.value = 'fc2'
  bySearch.value = ''
  bySelected.value = new Set()
  byRooms.value = []
  fc2Total.value = 0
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

function toggleBySel(id: number): void {  const s = new Set(bySelected.value)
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
  if (!isBaoyu.value) {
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
  // 鲍鱼：拉取子平台房间做候选
  if (!byPlat.value) {
    ui.warn('请先选择子平台')
    return
  }
  candidateMode.value = 'baoyu'
  bySearch.value = ''
  byRoomsLoading.value = true
  showByRooms.value = true
  try {
    const d = await api.baoyuRooms(Number(byPlat.value), '')
    let rooms = (d.rooms ?? []) as CandRoom[]
    if (mode === 'match') {
      const lines = [...new Set(newUrl.value.split(/[\n,]/).map((l) => l.trim()).filter(Boolean))]
      const matched = new Map<number, CandRoom>()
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

async function addBaoyuRoomIds(rooms: CandRoom[]): Promise<void> {
  if (!rooms.length) return
  creating.value = true
  let ok = 0
  let fail = 0
  for (const r of rooms) {
    try {
      await store.createRoom({
        platform: 'baoyu',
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
  await addBaoyuRoomIds(picked)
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

function coverKey(id: string, raw: string | null | undefined): string {
  return `${id}|${(raw ?? '').trim()}`
}

function markCoverBroken(id: string, raw: string | null | undefined): void {
  const next = new Map(brokenCovers.value)
  next.set(coverKey(id, raw), Date.now() + 60_000)
  brokenCovers.value = next
}

/** 该房间可展示的封面地址（无封面或冷却中为 `null`）。 */
function coverOf(room: Room): string | null {
  const url = coverUrl(room.runtime.cover)
  if (!url) return null
  const until = brokenCovers.value.get(coverKey(room.id, room.runtime.cover))
  if (until && Date.now() < until) return null
  return url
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

/** 正在录制：本次会话已写字节（与参考实现 `正在录制 {bytes}` 同格式）。 */
function statusLine2(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (rt.state !== 'Recording' || !rt.recorder) return ''
  return '正在录制 ' + fmtBytes(rt.recorder.bytes || 0)
}
/** 已录制：本次会话录制时长（与参考实现 `已录制 {duration}` 同格式）。 */
function statusLine3(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (rt.state !== 'Recording' || !rt.recorder) return ''
  return '已录制 ' + fmtDur(rt.recorder.duration_ms || 0)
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
  if (isBaoyu.value) {
    if (!byPlat.value) {
      ui.warn('请先选择子平台')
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
async function start(room: Room): Promise<void> {
  // 先即时探测一次：列表里的在线状态来自编排器周期探测，主播刚下播时
  // 最长会滞后一个周期。直接开录只会「闪一下退回绿色」，用户不知道原因。
  // 用 lite 模式：预检只需要「在不在播」，解析流协议留到真正开录时做
  // （BIGO 的 resolve 要走 native 握手，可能让「检查中…」白等约 10 秒）。
  setOverride(room.id, 'checking')
  try {
    const p = await store.probeRoom(room.id, true)
    if (!p.live) {
      delete overrides[room.id]
      ui.err('未开始录制：房间当前离线')
      return
    }
  } catch (e) {
    delete overrides[room.id]
    ui.err(`状态检测失败，未开始录制：${describeError(e)}`)
    return
  }
  try {
    // 乐观态：点下去立即显示「连接中…」，避免等 SSE 的空白闪回。
    setOverride(room.id, 'starting')
    await store.startRoom(room.id)
    ui.ok(`已请求开始录制：${room.name || room.live_url}`)
    // 后端是异步启动：若 15 秒内没进入任何「连接/录制/退避」态，说明探测/解析
    // 失败后静默回到 Idle，这里必须给一条明确提示，而不是让按钮默默变回绿色。
    window.setTimeout(() => {
      if (!overrides[room.id]) return
      const rt = store.runtimeOf(room.id)
      if (
        rt.state === 'Recording' ||
        rt.state === 'Starting' ||
        rt.state === 'Resolving' ||
        rt.state === 'Backoff'
      ) {
        return
      }
      delete overrides[room.id]
      ui.err(
        rt.last_error
          ? `未开始录制：${rt.last_error}`
          : '未开始录制：房间可能已离线，请点「刷新状态」后重试',
      )
    }, 15000)
  } catch (e) {
    delete overrides[room.id]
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
/** 参考实现的口径：只有 Resolving/Starting 算「连接中」，Probing 归在线/离线。 */
function isConnecting(room: Room): boolean {
  // 本地乐观态优先：点下「开始录制」到后端真正进入 Starting/Resolving 之间
  // 有一段（探测走代理时尤其长），按钮必须立刻转圈，否则看起来像没点上。
  reconcileOverride(room.id)
  if (overrideOf(room.id) === 'starting' || overrideOf(room.id) === 'checking') return true
  const s = store.runtimeOf(room.id).state
  return s === 'Starting' || s === 'Resolving'
}
function isLive(room: Room): boolean {
  return store.runtimeOf(room.id).live_status === 'live'
}
/** 非公开在秀类型（私密秀/P2P/群组秀），空串表示不是。 */
type ShowKind = 'private' | 'p2p' | 'group_show' | ''
function showKind(room: Room): ShowKind {
  const s = store.runtimeOf(room.id).live_status
  if (s === 'private') return 'private'
  if (s === 'p2p') return 'p2p'
  if (s === 'group_show') return 'group_show'
  return ''
}
function showLabel(room: Room): string {
  const k = showKind(room)
  if (k === 'private') return '私密秀'
  if (k === 'p2p') return 'P2P 秀'
  if (k === 'group_show') {
    const t = store.runtimeOf(room.id).room_name || ''
    if (t.includes('票务') || /ticket/i.test(t)) return '群组秀·门票'
    if (t.includes('计时') || /perminute/i.test(t)) return '群组秀·计时'
    return '群组秀'
  }
  return ''
}
function statusDotClass(room: Room): string {
  const k = showKind(room)
  if (k === 'private') return 'bg-fuchsia-500'
  if (k === 'p2p') return 'bg-indigo-500'
  if (k === 'group_show') return 'bg-cyan-500'
  return ''
}
function statusText(room: Room): string {
  const rt = store.runtimeOf(room.id)
  // 先对账本地乐观态（后端状态已到位就自动清掉），再读 override。
  reconcileOverride(room.id)
  const ov = overrideOf(room.id)
  if (!room.enabled) return '未监控'
  if (ov === 'checking') return '检查中…'
  if (ov === 'stopping') return '封装转移中…'
  if (rt.state === 'Recording') return '录制中'
  if (rt.state === 'Finalizing') return '封装转移中…'
  if (ov === 'starting') return '连接中…'
  if (rt.state === 'Backoff') return '已暂停（等待重试）'
  if (rt.state === 'Paused') return '已暂停'
  if (isConnecting(room)) return '连接中…'
  if (rt.state === 'Failed') return '异常'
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
  if (rt.live_status === 'live') return room.platform === 'stripchat' ? '大厅' : '在线'
  // 账号不存在/已删号是终态（后端已停止轮询），不是上游故障，也不该显示成普通离线。
  if (rt.live_status === 'not_found') return '账号不存在'
  const label = showLabel(room)
  if (label) return label
  return '离线'
}
function statusClass(room: Room): string {
  const rt = store.runtimeOf(room.id)
  if (!room.enabled) return 'text-slate-400'
  const ov = overrideOf(room.id)
  if (ov === 'stopping' || rt.state === 'Finalizing') return 'text-orange-500'
  if (rt.state === 'Recording') return 'text-red-600'
  if (ov === 'starting' || ov === 'checking') return 'text-amber-500'
  if (rt.state === 'Backoff' || rt.state === 'Paused') return 'text-orange-600'
  if (isConnecting(room)) return 'text-amber-500'
  if (rt.state === 'Failed') return 'text-amber-600'
  if (rt.last_error) {
    const code = String(rt.last_error.code ?? '').toUpperCase()
    if (code.includes('AUTH') || String(rt.last_error.message ?? '').includes('needLogin'))
      return 'text-amber-600'
    if (code === 'PROBE_FAILED') return 'text-slate-400'
  }
  if (!rt.live_status || rt.live_status === 'unknown')
    return rt.last_error ? 'text-amber-600' : 'text-amber-500'
  if (rt.live_status === 'not_found') return 'text-slate-400'
  if (rt.live_status === 'live') return 'text-green-600'
  const k = showKind(room)
  if (k === 'private') return 'text-fuchsia-600'
  if (k === 'group_show') return 'text-cyan-600'
  if (k === 'p2p') return 'text-indigo-600'
  return 'text-slate-400'
}

// ------------------------------------------------------- 定时兜底刷新

let refreshTimer: ReturnType<typeof setInterval> | null = null

onMounted(async () => {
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
        <SelDropdown v-model="newPlatform" :options="platformOptions" class="w-40 shrink-0" />

        <!-- 鲍鱼：子平台二级下拉 + 输入框 + 备注 + 添加 -->
        <template v-if="isBaoyu">
          <SelDropdown v-model="byPlat" :options="byPlatOptions" placeholder="选择子平台" class="w-48 shrink-0" />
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

        <!-- BIGO：地区分类下拉 + 输入框 + 备注 + 添加 -->
        <template v-else-if="isBigo">
          <SelDropdown v-model="bigoContinent" :options="bigoContinentOptions" class="w-28 shrink-0" />
          <SelDropdown v-model="bigoTab" :options="bigoTabOptions" class="w-32 shrink-0" />
          <input
            v-model="newUrl"
            type="text"
            placeholder="输入主播ID或直播间链接，每行一个，支持批量；留空点添加则弹 BIGO 在线房间列表"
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

        <!-- Stripchat：分区下拉 + 输入框 + 备注 + 添加 -->
        <template v-else-if="isStripchat">
          <SelDropdown v-model="stripTab" :options="STRIPCHAT_TABS" class="w-28 shrink-0" />
          <input
            v-model="newUrl"
            type="text"
            placeholder="输入主播名或直播间链接，每行一个，支持批量；留空点添加则弹 Stripchat 在线房间列表"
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

        <!-- FC2：分区下拉（成人区/普通区）+ 输入框 + 备注 + 添加 -->
        <template v-else-if="isFc2">
          <SelDropdown v-model="fc2Tab" :options="FC2_TABS" class="w-28 shrink-0" />
          <input
            v-model="newUrl"
            type="text"
            placeholder="输入 FC2 频道号或直播间链接，每行一个，支持批量；留空点添加则弹 FC2 在线房间列表"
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

        <!-- 其它平台：输入框 + 备注 + 添加 -->
        <template v-else>
          <input
            v-model="newUrl"
            type="text"
            placeholder="输入主播ID或直播间链接，每行一个，支持批量（如抖音房间号 60829777）"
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
            <th class="px-4 py-2.5 font-medium text-center">状态</th>
            <th class="px-4 py-2.5 font-medium text-center">正在录制</th>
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
                  @error="markCoverBroken(room.id, room.runtime.cover)"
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
              </div>
              <div
                v-if="room.runtime.last_error"
                class="text-[11px] text-red-500 font-mono truncate max-w-[200px]"
                :title="room.runtime.last_error.message"
              >
                {{ room.runtime.last_error.code }}
              </div>
            </td>
            <!-- 直播间标题 -->
            <td class="px-4 py-2.5 text-slate-600 max-w-[280px] truncate" :title="room.runtime.room_name">
              {{ room.runtime.room_name || room.live_url }}
            </td>
            <!-- 平台 -->
            <td class="px-4 py-2.5 text-center">
              <span class="inline-block px-2 py-0.5 rounded border border-slate-200 text-xs text-slate-500">
                {{ roomPlatformLabel(room) }}
              </span>
            </td>
            <!-- 状态 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span class="text-xs font-medium inline-flex items-center gap-1.5" :class="statusClass(room)">
                <span v-if="isRec(room)" class="w-1.5 h-1.5 rounded-full bg-red-500 animate-pulse"></span>
                <span v-else-if="isLive(room)" class="w-1.5 h-1.5 rounded-full bg-green-500"></span>
                <span v-else-if="showKind(room)" class="w-1.5 h-1.5 rounded-full" :class="statusDotClass(room)"></span>
                {{ statusText(room) }}
                <span
                  v-if="isRec(room) && gapsOf(room) > 0"
                  class="text-amber-500 font-mono"
                  :title="`已丢 ${gapsOf(room)} 片（CDN 跳号）`"
                >
                  ⚠{{ gapsOf(room) }}片
                </span>
              </span>
            </td>
            <!-- 正在录制：本次会话已写字节 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span v-if="statusLine2(room)" class="text-xs font-mono text-red-400/80">{{ statusLine2(room) }}</span>
              <span v-else class="text-xs text-slate-300">-</span>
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
                v-else-if="isRec(room)"
                title="停止录制"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-red-600 hover:bg-red-50 align-middle"
                @click="stop(room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor">
                  <rect x="6" y="6" width="12" height="12" rx="1.5" />
                </svg>
              </button>
              <button
                v-else-if="isConnecting(room)"
                title="连接中，点击取消"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-amber-500 hover:bg-amber-50 align-middle"
                @click="stop(room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4 animate-spin" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round">
                  <path d="M21 12a9 9 0 1 1-6.2-8.56" />
                </svg>
              </button>
              <button
                v-else
                :disabled="!room.enabled"
                :title="!room.enabled ? '请先开启「启用」监控' : '开始录制'"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md align-middle transition-colors"
                :class="!room.enabled ? 'text-slate-300 cursor-not-allowed' : 'text-blue-600 hover:bg-blue-50'"
                @click="start(room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor"><path d="M8 5v14l11-7z" /></svg>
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
                      v-if="coverUrl(r.cover)"
                      :src="coverUrl(r.cover) ?? ''"
                      class="w-full h-full object-cover"
                      loading="lazy"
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
                  <div class="aspect-[4/5] bg-slate-100 overflow-hidden">
                    <img
                      v-if="coverUrl(r.cover)"
                      :src="coverUrl(r.cover) ?? ''"
                      class="w-full h-full object-cover"
                      loading="lazy"
                    />
                    <div v-else class="w-full h-full flex items-center justify-center text-slate-300 text-xl">👤</div>
                  </div>
                  <div class="absolute top-1 left-1 flex gap-1">
                    <span v-if="r.online" class="px-1 py-0.5 rounded bg-green-500 text-white text-[9px] font-medium">在线</span>
                  </div>
                  <div class="px-1.5 py-1">
                    <div class="text-[11px] font-medium text-slate-700 truncate">{{ r.name }}</div>
                    <div class="text-[10px] text-slate-400">人气 {{ r.viewers }}</div>
                  </div>
                  <div
                    v-if="bySelected.has(r.room_id)"
                    class="absolute top-1 right-1 w-4 h-4 rounded-full bg-blue-600 text-white flex items-center justify-center text-[10px]"
                  >
                    ✓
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
