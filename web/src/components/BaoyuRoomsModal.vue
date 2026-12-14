<!-- 鲍鱼盒子房间选择弹窗（二级）。
     **为什么必须有这一层**：鲍鱼是聚合平台，房间链接是 `子平台ID/房间ID` 两段。
     让用户手输 `383/4306222` 等于要求他先知道子平台 id 表，所以这里把
     「登录 → 子平台 → 房间」这条链做成可视化的两步选择，勾选后批量建房间。

     数据全部来自后端 `/api/platforms/baoyu/*`，本组件不硬编码任何子平台名。 -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import type { BaoyuRoom, BaoyuSubPlatform, BaoyuTokenState } from '../api/types'
import { api } from '../api/client'
import { coverNameUrl, coverUrl } from '../api/cover'
import { useCoverPlaceholderRetry } from '../composables/useCoverPlaceholderRetry'
import { describeError, ui } from '../stores/ui'
import CheckBox from './CheckBox.vue'

const props = defineProps<{ platformLabel: string; platformId?: string }>()

/** 按平台 id 选一整套端点（鲍鱼 / 多彩结构完全对称）。 */
const ep =
  props.platformId === 'duocai'
    ? {
        state: api.duocaiState,
        platforms: api.duocaiPlatforms,
        rooms: api.duocaiRooms,
        login: api.duocaiLogin,
        guest: api.duocaiGuestLogin,
      }
    : {
        state: api.baoyuState,
        platforms: api.baoyuPlatforms,
        rooms: api.baoyuRooms,
        login: api.baoyuLogin,
        guest: api.baoyuGuestLogin,
      }

const emit = defineEmits<{
  close: []
  /** 用户确认后回传要添加的 `子平台ID/房间ID` 列表与显示名。 */
  pick: [items: Array<{ url: string; name: string }>]
}>()

/** 是否已填会员账号（决定能不能看会员池）。 */
const member = ref(false)
/** 当前登录态（会员/游客/未登录）。 */
const tokenState = ref<BaoyuTokenState | null>(null)
/**
 * 封面加载失败的子平台 id。
 *
 * 上游封面域名（`yn7ux.ooat88.com`）已经整体 404，服务端还照样下发 URL。
 * 不记这个集合的话每张卡都是浏览器的破图图标；记下来后退回首字母色块，
 * 至少还能看出是哪个站。
 */
const brokenCovers = ref<Set<number>>(new Set())

/**
 * 封面加载失败的房间（按 `room_id`）。
 *
 * 与子平台封面分开两个集合：子平台 id 与房间 id 都是整数，共用一个 `Set`
 * 会让「子平台 383 封面挂了」把「房间 383」也判成挂。
 */
const brokenRoomCovers = ref<Set<number>>(new Set())

function markRoomCoverBroken(id: number): void {
  const next = new Set(brokenRoomCovers.value)
  next.add(id)
  brokenRoomCovers.value = next
}

/** 本房封面取不到时改用「同名跨站封面」的房间 id（多彩/鲍鱼共用一个封面池）。 */
const nameFallbackRooms = ref<Set<number>>(new Set())

const {
  withRetry: withCoverRetry,
  bump: bumpCoverRetry,
  reset: resetCoverRetry,
  noteLoaded: noteCoverLoaded,
} = useCoverPlaceholderRetry()

function roomCover(r: BaoyuRoom): string | null {
  if (brokenRoomCovers.value.has(r.room_id)) return null
  const plat = props.platformId ?? 'baoyu'
  const key = `room:${r.room_id}`
  // 自己那张优先（多彩是 `duocai-img://` 真封面，f31 作为次选）。
  if (!nameFallbackRooms.value.has(r.room_id)) {
    const own = r.cover
      ? coverUrl(r.cover, plat)
      : r.cover2
        ? coverUrl(r.cover2, plat)
        : null
    if (own) return withCoverRetry(own, key)
  }
  // 同名兜底：另一个站缓存的同名主播封面（本地命中即读盘，未命中才回源）。
  const fallback = coverNameUrl(r.name, plat)
  return fallback ? withCoverRetry(fallback, key) : null
}

/** 房间封面载入：识别后端 1x1 占位并按阶梯补拉。 */
function onRoomCoverLoaded(r: BaoyuRoom, ev: Event): void {
  noteCoverLoaded(`room:${r.room_id}`, ev)
}

/** 封面失败：先换同名兜底试一次，再失败才标记碎图。 */
function onRoomCoverError(r: BaoyuRoom): void {
  const key = `room:${r.room_id}`
  if (!nameFallbackRooms.value.has(r.room_id) && r.name) {
    const next = new Set(nameFallbackRooms.value)
    next.add(r.room_id)
    nameFallbackRooms.value = next
    resetCoverRetry(key)
    return
  }
  markRoomCoverBroken(r.room_id)
  resetCoverRetry(key)
}

/** 子平台封面地址（带占位补拉计数）。 */
function subCover(p: BaoyuSubPlatform): string {
  return withCoverRetry(coverUrl(p.cover, 'baoyu') ?? '', `plat:${p.id}`)
}

function onSubCoverLoaded(p: BaoyuSubPlatform, ev: Event): void {
  noteCoverLoaded(`plat:${p.id}`, ev)
}

/** 子平台封面失败：最多换 3 次 URL（上游目录已整体 404 时尽快退回色块）。 */
function onSubCoverError(p: BaoyuSubPlatform): void {
  const key = `plat:${p.id}`
  if (bumpCoverRetry(key) >= 3) {
    resetCoverRetry(key)
    markCoverBroken(p.id)
  }
}

function markCoverBroken(id: number): void {
  const next = new Set(brokenCovers.value)
  next.add(id)
  brokenCovers.value = next
}

/** 封面可用（有 URL 且没加载失败过）。 */
function hasCover(p: BaoyuSubPlatform): boolean {
  return Boolean(p.cover) && !brokenCovers.value.has(p.id)
}
const platforms = ref<BaoyuSubPlatform[]>([])
const rooms = ref<BaoyuRoom[]>([])
/** 当前展开的子平台；0 表示还在第一层。 */
const plat = ref<BaoyuSubPlatform | null>(null)
const keyword = ref('')
/** 房间类型筛选：全部 / 免费 / 付费 / PK。 */
const kind = ref<'all' | 'free' | 'paid' | 'pk'>('all')
const roomKinds = [
  { v: 'all', t: '全部' },
  { v: 'free', t: '免费' },
  { v: 'paid', t: '付费' },
  { v: 'pk', t: 'PK' },
] as const
const busy = ref(false)
const loginBusy = ref<'member' | 'guest' | null>(null)
const error = ref('')
/** 已勾选的房间 id（只在当前子平台内有效）。 */
const picked = ref<Set<number>>(new Set())

const filteredRooms = computed(() => {
  const kw = keyword.value.trim().toLowerCase()
  let list = rooms.value
  // 免费 / 付费 / PK 来自多彩 f9/f10/f14（§37）；其它子平台这些字段恒为免费。
  if (kind.value === 'free') list = list.filter((r) => !r.paid)
  else if (kind.value === 'paid') list = list.filter((r) => r.paid)
  else if (kind.value === 'pk') list = list.filter((r) => r.in_pk)
  if (!kw) return list
  return list.filter(
    (r) => r.name.toLowerCase().includes(kw) || r.title.toLowerCase().includes(kw),
  )
})

const allPicked = computed(
  () => filteredRooms.value.length > 0 && filteredRooms.value.every((r) => picked.value.has(r.room_id)),
)

function toggle(id: number): void {
  const next = new Set(picked.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  picked.value = next
}

function toggleAll(): void {
  if (allPicked.value) {
    picked.value = new Set()
    return
  }
  picked.value = new Set(filteredRooms.value.map((r) => r.room_id))
}

/**
 * 读登录态。
 *
 * 与 `loadPlatforms` 分开：拉列表会真的打上游接口（有风控与限流成本），
 * 而登录态只读本地 token 缓存，打开弹窗就该立刻知道「现在是会员还是游客」。
 */
async function loadState(): Promise<void> {
  try {
    tokenState.value = await ep.state()
  } catch {
    // 登录态读不到不该挡住房间浏览，静默留空
    tokenState.value = null
  }
}

/**
 * 在线真值轮询（多彩 `f12==2`）。
 *
 * 列表里的 `live` 只是拉取那一刻的快照；30s 刷一次 `/online`（单次批量请求）
 * 才能让「未开播」标跟得上主播上下播，且不重新翻页、不重渲染封面。
 */
let onlineTimer: ReturnType<typeof setInterval> | null = null

async function refreshOnline(): Promise<void> {
  if (props.platformId !== 'duocai' || rooms.value.length === 0) return
  const ids = rooms.value.map((r) => r.room_id).filter((id) => id > 0).slice(0, 200)
  if (!ids.length) return
  try {
    const map = await api.duocaiOnline(ids)
    rooms.value = rooms.value.map((r) =>
      r.room_id in map ? { ...r, live: map[String(r.room_id)] } : r,
    )
  } catch {
    // 轮询失败静默：下一轮再试，不打扰用户
  }
}

onMounted(() => {
  onlineTimer = setInterval(refreshOnline, 30_000)
})
onUnmounted(() => {
  if (onlineTimer) clearInterval(onlineTimer)
})

async function loadPlatforms(): Promise<void> {
  busy.value = true
  error.value = ''
  try {
    const r = await ep.platforms()
    platforms.value = r.platforms
    member.value = r.member
  } catch (e) {
    error.value = describeError(e)
  } finally {
    busy.value = false
  }
}

/** 多彩走服务端搜索（`/room/list` f2=12），能搜到未开播房；鲍鱼没有搜索接口，只能本地过滤。 */
async function reloadRooms(p: BaoyuSubPlatform, q: string): Promise<void> {
  busy.value = true
  error.value = ''
  try {
    const r =
      props.platformId === 'duocai' ? await api.duocaiRooms(p.id, q) : await api.baoyuRooms(p.id)
    rooms.value = r.rooms
  } catch (e) {
    error.value = describeError(e)
  } finally {
    busy.value = false
  }
}

let kwTimer: ReturnType<typeof setTimeout> | null = null
watch(keyword, (v) => {
  if (props.platformId !== 'duocai' || !plat.value) return
  if (kwTimer) clearTimeout(kwTimer)
  const q = v.trim()
  const cur = plat.value
  kwTimer = setTimeout(() => {
    void reloadRooms(cur, q)
  }, 350)
})

async function openPlat(p: BaoyuSubPlatform): Promise<void> {
  plat.value = p
  rooms.value = []
  picked.value = new Set()
  keyword.value = ''
  busy.value = true
  error.value = ''
  try {
    const r = await ep.rooms(p.id)
    rooms.value = r.rooms
  } catch (e) {
    error.value = describeError(e)
  } finally {
    busy.value = false
  }
}

/**
 * 登录：`kind='member'` 走账号密码，`kind='guest'` 走游客。
 *
 * 两个按钮共用一个函数而不是各写一遍：成功后的动作（刷新登录态 + 重拉列表）
 * 完全一样，分开写必然有一处忘了刷新列表，用户会看到「登录成功但子平台还是旧的」。
 */
async function doLogin(kind: 'member' | 'guest'): Promise<void> {
  loginBusy.value = kind
  error.value = ''
  try {
    const r = kind === 'member' ? await ep.login() : await ep.guest()
    if (r.ok) {
      ui.ok(r.message)
      await loadState()
      await loadPlatforms()
    } else {
      ui.err(r.message)
    }
  } catch (e) {
    error.value = describeError(e)
  } finally {
    loginBusy.value = null
  }
}

/** 登录态文案与配色。 */
const stateBadge = computed(() => {
  const s = tokenState.value
  if (!s || s.active === 'none') {
    return { text: '未登录', cls: 'bg-slate-100 text-slate-500' }
  }
  if (s.active === 'member') {
    return { text: '会员已登录', cls: 'bg-emerald-50 text-emerald-600' }
  }
  return { text: '游客模式', cls: 'bg-amber-50 text-amber-600' }
})

function confirm(): void {
  if (!plat.value) return
  const list = rooms.value.filter((r) => picked.value.has(r.room_id))
  if (!list.length) {
    ui.warn('还没勾选任何房间')
    return
  }
  emit(
    'pick',
    list.map((r) => ({
      // 合并视图（plat.id=0）用房间自己的频道 id 拼 URL；单频道视图回退当前子平台。
      url: `${r.menu || plat.value!.id}/${r.room_id}`,
      name: r.name || r.title || String(r.room_id),
    })),
  )
}

onMounted(() => {
  void loadState()
  void loadPlatforms()
})
</script>

<template>
  <Teleport to="body">
    <div class="fixed inset-0 z-[85] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4" @click.self="emit('close')">
      <div class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-2xl max-h-[85vh] flex flex-col overflow-hidden">
        <!-- 头部 -->
        <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
          <span class="w-2 h-2 rounded-full bg-emerald-500"></span>
          <span class="text-base font-semibold text-slate-800">{{ platformLabel }} 房间</span>
          <span class="text-[11px] px-1.5 py-0.5 rounded" :class="stateBadge.cls">
            {{ stateBadge.text }}
          </span>
          <span
            v-if="tokenState && tokenState.active !== 'none' && (platformId === 'duocai' || tokenState.expires_at_ms > 0)"
            class="text-[10px] text-slate-400 tabular-nums"
          >
            {{ platformId === 'duocai' ? '持久有效（不失效）' : (tokenState.active === 'guest' ? '30 分钟有效' : '6 小时有效') }}
          </span>
          <!-- 两个按钮并排：会员走账号密码，游客不需要凭据。
               分开而不是一个「登录」加下拉：这两件事的失败原因完全不同
               （账号错 vs 游客额度用尽），用户要能直接点对的那一个。 -->
          <div class="ml-auto flex items-center gap-1.5">
            <button
              type="button"
              class="px-2.5 py-1 rounded-md border border-slate-300 text-[11px] text-slate-600 hover:bg-slate-50 disabled:opacity-50"
              :disabled="loginBusy !== null"
              @click="doLogin('guest')"
            >
              {{ loginBusy === 'guest' ? '登录中…' : '游客登录' }}
            </button>
            <button
              type="button"
              class="px-2.5 py-1 rounded-md bg-emerald-600 text-white text-[11px] font-medium hover:bg-emerald-700 disabled:opacity-50"
              :disabled="loginBusy !== null"
              @click="doLogin('member')"
            >
              {{ loginBusy === 'member' ? '登录中…' : '账号登录' }}
            </button>
          </div>
          <button
            type="button"
            class="ml-1 w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
            @click="emit('close')"
          >
            ×
          </button>
        </div>

        <!-- 面包屑 -->
        <div class="px-5 py-2 border-b border-slate-100 bg-slate-50/40 flex items-center gap-1.5 text-xs shrink-0">
          <button type="button" class="text-slate-500 hover:text-blue-600" @click="plat = null">子平台</button>
          <template v-if="plat">
            <span class="text-slate-300">/</span>
            <span class="text-slate-800 font-medium">{{ plat.name }}</span>
            <span class="text-slate-400 tabular-nums">· {{ rooms.length }} 间</span>
          </template>
          <span v-if="busy" class="ml-auto text-slate-400">加载中…</span>
        </div>

        <div class="px-5 py-3 overflow-auto flex-1 min-h-0">
          <p v-if="error" class="text-xs text-red-600 bg-red-50 border border-red-200 rounded-lg px-3 py-2 mb-2">
            {{ error }}
          </p>

          <!-- 第一层：子平台 -->
          <div v-if="!plat" class="grid grid-cols-1 sm:grid-cols-2 gap-2">
            <button
              v-for="p in platforms"
              :key="p.id"
              type="button"
              class="text-left rounded-xl border border-slate-200 hover:border-emerald-300 hover:shadow-sm transition-all px-3 py-2.5 flex items-center gap-2.5 bg-white"
              @click="openPlat(p)"
            >
              <img
                v-if="hasCover(p)"
                :src="subCover(p)"
                alt=""
                class="w-9 h-9 rounded-lg object-cover bg-slate-100 shrink-0"
                referrerpolicy="no-referrer"
                @load="onSubCoverLoaded(p, $event)"
                @error="onSubCoverError(p)"
              />
              <span
                v-else
                class="w-9 h-9 rounded-lg bg-gradient-to-br from-emerald-500 to-teal-500 text-white text-xs font-bold flex items-center justify-center shrink-0"
              >
                {{ (p.name || p.channel).slice(0, 1) }}
              </span>
              <span class="flex-1 min-w-0">
                <span class="flex items-center gap-1.5 min-w-0">
                  <span class="text-[13px] font-semibold text-slate-800 truncate">{{ p.name }}</span>
                  <span class="text-[10px] text-slate-400 truncate shrink-0">{{ p.channel }}</span>
                </span>
                <span class="block mt-0.5 text-[11px] text-slate-500 tabular-nums">{{ p.room_count }} 间</span>
              </span>
              <span class="text-slate-300 shrink-0">›</span>
            </button>
            <p v-if="!platforms.length && !busy" class="col-span-2 text-xs text-slate-400 py-6 text-center">
              没有拿到子平台列表，先点右上角「游客登录」或「账号登录」。
            </p>
          </div>

          <!-- 第二层：房间 -->
          <div v-else class="flex flex-col gap-2">
            <div class="flex items-center gap-2">
              <input
                v-model="keyword"
                class="flex-1 min-w-[160px] px-3 py-1.5 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
                placeholder="搜索主播名"
              />
              <button
                type="button"
                class="px-2.5 py-1.5 rounded-lg border border-slate-200 text-[11px] text-slate-600 hover:border-blue-300 hover:text-blue-600"
                @click="toggleAll"
              >
                {{ allPicked ? '取消全选' : '全选' }}
              </button>
            </div>
            <div class="flex items-center gap-1.5">
              <button
                v-for="k in roomKinds"
                :key="k.v"
                type="button"
                class="px-2 py-0.5 rounded-full border text-[11px] transition-colors"
                :class="
                  kind === k.v
                    ? 'border-blue-400 bg-blue-50 text-blue-600'
                    : 'border-slate-200 text-slate-500 hover:border-slate-300'
                "
                @click="kind = k.v"
              >
                {{ k.t }}
              </button>
            </div>
            <div class="max-h-[46vh] overflow-auto flex flex-col">
              <label
                v-for="r in filteredRooms"
                :key="r.room_id"
                class="flex items-center gap-2.5 px-2 py-1.5 rounded-lg hover:bg-slate-50 cursor-pointer"
              >
                <CheckBox :checked="picked.has(r.room_id)" @change="toggle(r.room_id)" />
                <span
                  class="w-1.5 h-1.5 rounded-full shrink-0"
                  :class="
                    (props.platformId === 'duocai' ? r.live !== false : r.online)
                      ? 'bg-emerald-500'
                      : 'bg-slate-300'
                  "
                  :title="
                    props.platformId === 'duocai'
                      ? r.live === false
                        ? '未开播'
                        : '在播（多彩 f12==2）'
                      : r.online
                        ? '在线'
                        : '离线'
                  "
                ></span>
                <img
                  v-if="roomCover(r)"
                  :src="roomCover(r) ?? ''"
                  alt=""
                  class="w-6 h-6 rounded object-cover bg-slate-100 shrink-0"
                  :class="props.platformId === 'duocai' && r.live === false ? 'grayscale opacity-60' : ''"
                  referrerpolicy="no-referrer"
                  @load="onRoomCoverLoaded(r, $event)"
                  @error="onRoomCoverError(r)"
                />
                <span
                  v-else
                  class="w-6 h-6 rounded bg-slate-100 text-slate-400 text-[10px] font-semibold flex items-center justify-center shrink-0"
                >
                  {{ (r.name || '?').slice(0, 1) }}
                </span>
                <span class="text-[13px] text-slate-800 truncate flex-1 min-w-0">{{ r.name }}</span>
                <span
                  v-if="r.city"
                  class="text-[10px] text-slate-400 shrink-0 max-w-[64px] truncate"
                  :title="r.city"
                >
                  {{ r.city }}
                </span>
                <span
                  v-if="r.live === false"
                  class="px-1 py-0.5 rounded bg-slate-100 text-slate-500 text-[10px] font-semibold shrink-0"
                  title="未开播或非真人房"
                >
                  未开播
                </span>
                <span
                  v-else-if="r.in_pk"
                  class="px-1 py-0.5 rounded bg-rose-50 text-rose-600 text-[10px] font-semibold shrink-0"
                  :title="`PK 场次 ${r.pk_id}`"
                >
                  PK
                </span>
                <span
                  v-else-if="r.paid"
                  class="px-1 py-0.5 rounded bg-amber-50 text-amber-600 text-[10px] font-semibold shrink-0 tabular-nums"
                  title="付费房"
                >
                  {{ r.price }}{{ r.pay_unit === 'minute' ? '鑽/分' : r.pay_unit === 'session' ? '鑽/場' : '鑽' }}
                </span>
                <span
                  v-else
                  class="px-1 py-0.5 rounded bg-emerald-50 text-emerald-600 text-[10px] shrink-0"
                >
                  免费
                </span>
                <span v-if="r.viewers" class="text-[11px] text-slate-400 tabular-nums shrink-0">{{ r.viewers }}</span>
              </label>
              <p v-if="!filteredRooms.length && !busy" class="text-xs text-slate-400 py-6 text-center">
                这个子平台下没有房间。
              </p>
            </div>
          </div>
        </div>

        <!-- 底部 -->
        <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex items-center justify-between shrink-0">
          <span class="text-[11px] text-slate-400 tabular-nums">
            {{ plat ? `已勾选 ${picked.size} 间` : '选一个子平台继续' }}
          </span>
          <div class="flex items-center gap-2">
            <button
              type="button"
              class="px-3.5 py-1.5 rounded-lg border border-slate-200 text-sm text-slate-600 hover:bg-slate-50"
              @click="emit('close')"
            >
              取消
            </button>
            <button
              type="button"
              class="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700 disabled:opacity-50"
              :disabled="!picked.size"
              @click="confirm"
            >
              添加 {{ picked.size || '' }}
            </button>
          </div>
        </div>
      </div>
    </div>
  </Teleport>
</template>
