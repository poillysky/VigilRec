<!-- 平台配置弹窗。
     **字段全部来自后端能力矩阵**：`fields` 由 `/api/platforms` 下发，这里只按
     `type` 渲染对应控件，绝不硬编码「douyin 有 quality」这类知识。
     中文标签是展示层的事：后端只给 key，翻译表放在本文件。 -->
<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import type { BaoyuSubPlatform, BaoyuTokenState, Platform, PlatformField } from '../api/types'
import { api } from '../api/client'
import { describeError, ui } from '../stores/ui'
import SelDropdown from './SelDropdown.vue'
import SwToggle from './SwToggle.vue'
import MouflonKeysModal from './MouflonKeysModal.vue'
import BaoyuRoomsModal from './BaoyuRoomsModal.vue'
import BaoyuSubProxyModal from './BaoyuSubProxyModal.vue'
import PlatformAdvancedModal from './PlatformAdvancedModal.vue'
import PlatformHealthModal from './PlatformHealthModal.vue'

const props = defineProps<{
  platform: Platform | null
  /** 当前已保存的平台配置（可能为空对象）。 */
  value: Record<string, unknown>
  saving?: boolean
}>()

const emit = defineEmits<{
  close: []
  save: [patch: Record<string, unknown>]
  /** 鲍鱼二级弹窗勾选完房间后回传（父级负责批量建房间）。 */
  pick: [items: Array<{ url: string; name: string }>]
}>()

const draft = ref<Record<string, unknown>>({})

/**
 * 把后端配置摊平成一维草稿。
 *
 * `platforms_cfg.<id>` 有两层：固定字段（`enabled`/`use_proxy`/`password`…）
 * 与平台私有参数 `extra`（`quality`/`app_id`…，落点由能力矩阵声明）。弹窗按
 * 矩阵字段渲染一维表单，所以 `extra` 要摊到顶层，否则 `draft.quality` 永远是
 * `undefined`，用户保存过的档位回显不出来、每次打开都退回默认值。
 *
 * `extra` 本身不进草稿：它是个对象，逐字段提交时会把整块 map 当值发出去。
 */
function flatten(cfg: Record<string, unknown>): Record<string, unknown> {
  const { extra, ...rest } = cfg
  return { ...rest, ...((extra as Record<string, unknown> | undefined) ?? {}) }
}

watch(
  () => [props.platform?.id, props.value],
  () => {
    draft.value = flatten(props.value)
  },
  { immediate: true, deep: true },
)

/**
 * 已切换成明文的密码字段。
 *
 * 按 key 记而不是单个布尔：一个平台可能同时有 `password` 与 `token` 两个密文
 * 字段，共用一个开关会让「看一眼密码」把 token 也一起露出来。
 */
/**
 * 后端对密文只回 `***`，那不是真实值。
 *
 * 直接把它当内容显示有两个后果：眼睛点开看到的是三个星号（用户以为密码就是它），
 * 以及「没动过这个字段」与「值恰好是 ***」在草稿里长得一样。
 */
function isMasked(v: unknown): boolean {
  // `***`：整段掩码（密码等）；`⋯`：平台 Cookie 的中间打码块。
  return typeof v === 'string' && (v.includes('***') || v.includes('⋯'))
}

const revealed = ref<Set<string>>(new Set())

/**
 * 按需读回来的明文，按字段 key 缓存。
 *
 * **不写进 `draft`**：`draft` 是「待提交的改动」，把已保存的明文塞进去会让
 * 「看一眼密码」变成一次隐式回写——万一后端对同值也取号，就等于每点一次
 * 眼睛都推一次配置版本，别的客户端乐观锁跟着失败。看一眼只是看一眼。
 */
const peeked = ref<Record<string, string>>({})
const peekBusy = ref<string | null>(null)

/**
 * 点眼睛：切明文/密文；密文状态下第一次点要先取真值。
 *
 * `GET /api/config` 只给 `***`，所以「看已保存的密码」必须单独发一次
 * `POST /api/secret`（单字段、白名单、受保护路由）。取不到就退回只看
 * 当前输入内容，并提示原因。
 */
async function toggleReveal(key: string): Promise<void> {
  const next = new Set(revealed.value)
  if (next.has(key)) {
    next.delete(key)
    revealed.value = next
    return
  }

  const current = draft.value[key]
  if (isMasked(current) && peeked.value[key] === undefined && !peekBusy.value) {
    const field = secretField(key)
    if (!field) {
      ui.warn('该字段不支持回读明文')
      return
    }
    peekBusy.value = key
    try {
      const r = await api.readSecret(field)
      peeked.value = { ...peeked.value, [key]: r.value }
    } catch (e) {
      ui.err(describeError(e))
      return
    } finally {
      peekBusy.value = null
    }
  }
  next.add(key)
  revealed.value = next
}

/**
 * 字段 key → `/api/secret` 的路径。
 *
 * 后端白名单只认 `platforms_cfg.<id>.password` 与 `platforms_cfg.<id>.cookie`；
 * 其余声明的密文字段（比如将来某个平台的 `token`）没有回读通道，返回 null
 * 让调用方提示，而不是拿一个猜的路径去打接口。
 */
function secretField(key: string): string | null {
  const id = props.platform?.id
  if (!id) return null
  if (key === 'password' || key === 'cookie') return `platforms_cfg.${id}.${key}`
  return null
}

/**
 * Cookie 文本域当前该显示什么。
 *
 * 遮住时显示后端下发的「中间打码」串（首尾可读、中间 `⋯⋯`），点眼睛后
 * 显示 `POST /api/secret` 回读的完整值；用户在明文状态下改写则直接走草稿。
 */
function secretTextValue(key: string): string {
  if (revealed.value.has(key) && peeked.value[key] !== undefined) return peeked.value[key]
  return str(draft.value[key] ?? '')
}

/** 密码框当前该显示什么。 */
function passwordValue(key: string): string {
  if (peeked.value[key] !== undefined) return peeked.value[key]
  const v = draft.value[key]
  return isMasked(v) ? '' : str(v ?? '')
}

/** 用户开始改写这个字段时，丢掉旧的回读值。 */
function onPasswordInput(key: string, value: string): void {
  if (peeked.value[key] !== undefined) {
    const next = { ...peeked.value }
    delete next[key]
    peeked.value = next
  }
  setField(key, value)
}

const allFields = computed<PlatformField[]>(() => props.platform?.fields ?? [])

/**
 * `mouflon_keys` 不进普通字段网格。
 *
 * 它的真实语义是「**用哪几条 pkey 去匹配**」——一个从密钥表里选的集合，
 * 不是一个自由文本。矩阵里只能声明成 `textarea`（`PlatformField` 只有
 * select/text/textarea 三态），但让用户手敲 pkey 列表等于要求他先知道
 * 密钥表里有什么。所以这里摘出来单独渲染成勾选列表，数据源是
 * `/api/mouflon/keys`（`has_mouflon` 为真时才出现）。
 */
const fields = computed<PlatformField[]>(() =>
  allFields.value.filter((f) => f.key !== 'mouflon_keys'),
)

/** 该平台是否用 MOUFLON 加密（矩阵里声明了 `mouflon_keys` 就是）。 */
const hasMouflon = computed(() => allFields.value.some((f) => f.key === 'mouflon_keys'))

// ------------------------------------------------------------------ 中文词表

/** 平台 id → 中文名。品牌名保留原文的用原文（Agora / Stripchat）。 */
const PLATFORM_LABELS: Record<string, string> = {
  generic: '通用直链',
  agora: 'Agora 实时流',
  baoyu: '鲍鱼盒子',
  duocai: '多彩',
  douyin: '抖音',
  stripchat: 'Stripchat',
}

/** 协议形态 → 中文说明（后端 `form_label` 已是中文，这里只兜底）。 */
const FORM_LABELS: Record<string, string> = {
  flv: 'FLV 直拉',
  private_hls: '私有加密 HLS',
  webrtc: 'WebRTC 实时流',
  direct: '签名接口 + 直链',
}

/** 字段 key → 中文标签。 */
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

/** 下拉项 value → 中文名。后端只给裸值（origin/hd/sd），翻译在前端。 */
const OPTION_LABELS: Record<string, string> = {
  origin: '原画（最高码率）',
  uhd: '超高清',
  hd: '高清',
  sd: '标清',
  ld: '流畅（最低）',
  // FC2 档位（fc2-live-dl-go 的 mode → 码率映射）。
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

function platformLabel(p: Platform | null): string {
  if (!p) return ''
  return PLATFORM_LABELS[p.id] ?? p.name
}

function formLabel(p: Platform | null): string {
  if (!p) return ''
  return FORM_LABELS[p.form ?? ''] ?? p.form_label ?? ''
}

function fieldLabel(f: PlatformField): string {
  return FIELD_LABELS[f.key] ?? f.key
}

function optionLabel(v: string): string {
  return OPTION_LABELS[v] ?? v
}

function options(f: PlatformField): Array<{ value: string; label: string }> {
  return (f.options ?? []).map((o) => ({ value: o, label: optionLabel(o) }))
}

/**
 * 下拉框显示值。
 *
 * 配置里空串表示「未设置」，但下拉选项是固定枚举（如 `language` 只有
 * en-US / zh-CN）。直接绑空串会让按钮永远停在「请选择」，看起来像下拉
 * 坏了。当前值不在选项里时回落到后端声明的 default（保证在 options 内）。
 */
function selectValue(f: PlatformField): string {
  const cur = str(draft.value[f.key] ?? f.default)
  if (f.options?.includes(cur)) return cur
  return f.default || f.options?.[0] || ''
}

function str(v: unknown): string {
  return typeof v === 'string' ? v : v === undefined || v === null ? '' : String(v)
}

function bool(v: unknown): boolean {
  return v === true
}

function setField(key: string, v: unknown): void {
  draft.value = { ...draft.value, [key]: v }
}

// ---------------------------------------------------------------- MOUFLON 密钥

/**
 * 密钥表只留入口。
 *
 * 详细内容（勾选 / 同步 / 增删）在 `MouflonKeysModal`：密钥表是**全局**的
 * 一张表，所有用 MOUFLON 的平台共用，塞进本弹窗会让「配置这个平台」与
 * 「维护全局密钥」两件事混在一起。这里只显示当前已选条数并给出入口。
 */
const mouflonOpen = ref(false)

/** 二级「高级设置」：每个平台一份完整 profile。 */
const advancedOpen = ref(false)

/** 二级「平台连通性」：域名自检。 */
const healthOpen = ref(false)

/** 当前草稿里已勾选的 pkey 集合（空 = 用全部）。 */
const selectedKeys = computed<string[]>(() =>
  str(draft.value.mouflon_keys)
    .split(',')
    .map((x) => x.trim())
    .filter(Boolean),
)

function onMouflonSelected(v: string): void {
  setField('mouflon_keys', v)
}

// ---------------------------------------------------------------- 鲍鱼房间

/**
 * 聚合平台才有「子平台 → 房间」两级结构。
 *
 * 判据是 `platform.id === 'baoyu'` 而不是「有没有 username 字段」：后者会让
 * 任何将来带账号的平台都长出这个按钮，而两级房间只有鲍鱼一家有。
 */
/** 能力位由后端 `/api/platforms` 下发；组件不再判 `id === 'baoyu'`。 */
const caps = computed(() => props.platform?.capabilities)
/**
 * 聚合平台（鲍鱼/多彩）端点选择器：多彩=鲍鱼 449 同一后端，接口形态对称，
 * 只是前缀不同。其它平台用不到这些接口，回退到鲍鱼也无妨。
 */
const aggEp = computed(() =>
  props.platform?.id === 'duocai'
    ? {
        state: api.duocaiState,
        platforms: api.duocaiPlatforms,
        login: api.duocaiLogin,
        guest: api.duocaiGuestLogin,
      }
    : {
        state: api.baoyuState,
        platforms: api.baoyuPlatforms,
        login: api.baoyuLogin,
        guest: api.baoyuGuestLogin,
      },
)
const baoyuOpen = ref(false)
/** 二级「子平台代理」：三态覆盖，缺省继承平台开关。 */
const subProxyOpen = ref(false)
/** 当前草稿里的子平台代理覆盖（传给二级弹窗）。 */
const subProxyMap = computed<Record<string, boolean>>(
  () => (draft.value.sub_proxies as Record<string, boolean> | undefined) ?? {},
)

/**
 * 聚合平台登录态（鲍鱼 / 多彩，二者同后端，端点见 `aggEp`）。
 *
 * 放在**平台配置弹窗**里而不是只在房间浏览弹窗里：登录是「配这个平台」的
 * 一步，用户填完账号密码就想立刻验证，不该先点「浏览房间」再找登录按钮。
 * 房间浏览弹窗里也有一份（进去之后 token 可能刚好过期）。
 *
 * 用 `peek` 语义只读缓存，打开弹窗不触发登录——自动登录会顶号。
 */
const baoyuState = ref<BaoyuTokenState | null>(null)
const baoyuBusy = ref<'member' | 'guest' | null>(null)

async function loadBaoyuState(): Promise<void> {
  if (!caps.value?.login) return
  try {
    baoyuState.value = await aggEp.value.state()
  } catch {
    // 登录态读不到不该挡住配置本身，静默留空（按钮仍可点）
    baoyuState.value = null
  }
  await loadBaoyuSubs()
}

/**
 * 子平台列表（仅聚合平台）。
 *
 * 来源是登录后的 `/api/platforms/baoyu/platforms`；未登录/请求失败时留空，
 * 配置区显示「登录后可选择」，不阻塞其它字段保存。
 */
const baoyuSubs = ref<BaoyuSubPlatform[]>([])

async function loadBaoyuSubs(): Promise<void> {
  if (!caps.value?.login) return
  try {
    baoyuSubs.value = (await aggEp.value.platforms()).platforms
  } catch {
    baoyuSubs.value = []
  }
}

/**
 * 登录（`member` 走账号密码，`guest` 走游客）。
 *
 * 两个按钮共用一段：成功后的动作完全一样（刷新状态 + 重载子平台列表）。
 * 失败原因不同，所以按钮分开而不是做成一个带下拉的「登录」。
 */
async function baoyuLogin(kind: 'member' | 'guest'): Promise<void> {
  baoyuBusy.value = kind
  try {
    const r = kind === 'member' ? await aggEp.value.login() : await aggEp.value.guest()
    if (r.ok) ui.ok(r.message)
    else ui.err(r.message)
    await loadBaoyuState()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    baoyuBusy.value = null
  }
}

/** 登录态胶囊：未登录 / 游客 / 会员。 */
const baoyuBadge = computed(() => {
  const st = baoyuState.value
  if (!st || st.active === 'none') return { text: '未登录', cls: 'bg-slate-100 text-slate-500' }
  if (st.active === 'member') return { text: '会员已登录', cls: 'bg-emerald-50 text-emerald-600' }
  return { text: '游客模式', cls: 'bg-amber-50 text-amber-600' }
})

function onBaoyuPick(items: Array<{ url: string; name: string }>): void {
  baoyuOpen.value = false
  emit('pick', items)
}

function save(): void {
  emit('save', { ...draft.value })
}

function onBackdrop(e: MouseEvent): void {
  if (e.target === e.currentTarget) emit('close')
}

watch(
  () => props.platform?.id,
  () => {
    baoyuState.value = null
    void loadBaoyuState()
  },
  { immediate: true },
)
</script>

<template>
  <!-- 密钥表二级弹窗 -->
  <MouflonKeysModal
    v-if="mouflonOpen"
    :model-value="str(draft.mouflon_keys)"
    :platform-label="platformLabel(platform)"
    @close="mouflonOpen = false"
    @update:model-value="onMouflonSelected"
  />

    <BaoyuRoomsModal
      v-if="baoyuOpen"
      :platform-label="platformLabel(platform)"
      :platform-id="platform?.id"
      @close="baoyuOpen = false"
      @pick="onBaoyuPick"
    />

    <BaoyuSubProxyModal
      v-if="subProxyOpen && platform"
      :platform-label="platformLabel(platform)"
      :subs="baoyuSubs"
      :model-value="subProxyMap"
      @update:model-value="(v: Record<string, boolean>) => setField('sub_proxies', v)"
      @close="subProxyOpen = false"
    />

  <PlatformAdvancedModal
    v-if="advancedOpen && platform"
    :platform="platform.id"
    :platform-label="platformLabel(platform)"
    @close="advancedOpen = false"
  />

  <PlatformHealthModal
    v-if="healthOpen && platform"
    :platform="platform.id"
    :platform-label="platformLabel(platform)"
    @close="healthOpen = false"
  />

  <Teleport to="body">
    <transition name="fade">
      <div
        v-if="platform"
        class="fixed inset-0 z-[80] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4"
        @click="onBackdrop"
      >
        <div
          class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-lg max-h-[85vh] flex flex-col overflow-hidden"
          role="dialog"
          aria-modal="true"
        >
          <!-- 头部 -->
          <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
            <span class="w-2 h-2 rounded-full bg-indigo-500"></span>
            <span class="text-base font-semibold text-slate-800">{{ platformLabel(platform) }} 配置</span>
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-slate-100 text-slate-500">
              {{ formLabel(platform) }}
            </span>
            <button
              type="button"
              class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
              @click="emit('close')"
            >
              ×
            </button>
          </div>

          <!-- 表单体 -->
          <div class="px-5 py-4 overflow-auto flex flex-col gap-3.5">
            <!-- 启用 + 代理 -->
            <div class="grid grid-cols-2 gap-3">
              <div class="flex items-center justify-between px-3 py-2 rounded-lg border border-slate-200 bg-slate-50">
                <span class="text-sm text-slate-700">启用该平台</span>
                <SwToggle
                  :model-value="bool(draft.enabled)"
                  @update:model-value="(v) => setField('enabled', v)"
                />
              </div>
              <div class="flex items-center justify-between px-3 py-2 rounded-lg border border-slate-200 bg-slate-50">
                <span class="text-sm text-slate-700">走网络代理</span>
                <SwToggle
                  :model-value="bool(draft.use_proxy)"
                  @update:model-value="(v) => setField('use_proxy', v)"
                />
              </div>
            </div>

            <!-- 能力矩阵字段：短字段一行两个，多行文本独占整行 -->
            <div class="grid grid-cols-2 gap-x-3 gap-y-3">
              <div
                v-for="f in fields"
                :key="f.key"
                class="flex flex-col gap-1"
                :class="f.type === 'textarea' ? 'col-span-2' : ''"
              >
                <!-- Cookie 的眼睛放在标签行右侧，输入区保持干净可读。 -->
                <div v-if="f.key === 'cookie'" class="flex items-center justify-between gap-2 h-6">
                  <span class="text-xs font-medium text-slate-500">{{ fieldLabel(f) }}</span>
                  <button
                    type="button"
                    class="w-7 h-7 flex items-center justify-center rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100 disabled:opacity-50"
                    :disabled="peekBusy === f.key"
                    :title="revealed.has(f.key) ? '隐藏' : '显示'"
                    @click="toggleReveal(f.key)"
                  >
                    <svg
                      viewBox="0 0 24 24"
                      class="w-4 h-4"
                      fill="none"
                      stroke="currentColor"
                      stroke-width="1.7"
                      stroke-linecap="round"
                      stroke-linejoin="round"
                    >
                      <path d="M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z" />
                      <circle cx="12" cy="12" r="2.6" />
                      <path v-if="revealed.has(f.key)" d="M4 20 20 4" />
                    </svg>
                  </button>
                </div>
                <span v-else class="text-xs font-medium text-slate-500">{{ fieldLabel(f) }}</span>
                <SelDropdown
                  v-if="f.type === 'select'"
                  :model-value="selectValue(f)"
                  :options="options(f)"
                  @update:model-value="(v) => setField(f.key, v)"
                />
                <div v-else-if="f.type === 'textarea'">
                  <textarea
                    :rows="f.key === 'cookie' ? 5 : 3"
                    class="w-full px-3 py-2 border border-slate-300 rounded-lg text-xs font-mono resize-none focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
                    :readonly="f.key === 'cookie' && isMasked(draft[f.key]) && !revealed.has(f.key)"
                    :value="
                      f.key === 'cookie' ? secretTextValue(f.key) : str(draft[f.key] ?? f.default)
                    "
                    :placeholder="
                      f.key === 'cookie'
                        ? '从浏览器开发者工具复制整段 Cookie'
                        : '请输入' + fieldLabel(f)
                    "
                    @input="
                      f.key === 'cookie'
                        ? onPasswordInput(f.key, ($event.target as HTMLTextAreaElement).value)
                        : setField(f.key, ($event.target as HTMLTextAreaElement).value)
                    "
                    @click="
                      f.key === 'cookie' && isMasked(draft[f.key]) && !revealed.has(f.key)
                        ? toggleReveal(f.key)
                        : undefined
                    "
                  />
                </div>
                <div v-else class="relative">
                  <input
                    class="w-full px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
                    :class="f.type === 'password' ? 'pr-9' : ''"
                    :type="f.type === 'password' && !revealed.has(f.key) ? 'password' : 'text'"
                    :value="
                      f.type === 'password'
                        ? passwordValue(f.key)
                        : str(draft[f.key] ?? f.default)
                    "
                    :placeholder="
                      f.type === 'password'
                        ? isMasked(draft[f.key])
                          ? '已设置'
                          : '请输入' + fieldLabel(f)
                        : f.default
                          ? '留空使用 ' + f.default
                          : '请输入' + fieldLabel(f)
                    "
                    @input="
                      f.type === 'password'
                        ? onPasswordInput(f.key, ($event.target as HTMLInputElement).value)
                        : setField(f.key, ($event.target as HTMLInputElement).value)
                    "
                  />
                  <!-- 眼睛：密文状态下点一次会按需读回真值（`POST /api/secret`），
                       之后再点只是切换显隐。 -->
                  <button
                    v-if="f.type === 'password'"
                    type="button"
                    class="absolute right-1.5 top-1/2 -translate-y-1/2 w-7 h-7 flex items-center justify-center rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100 disabled:opacity-50"
                    :disabled="peekBusy === f.key"
                    :title="revealed.has(f.key) ? '隐藏' : '显示'"
                    @click="toggleReveal(f.key)"
                  >
                    <svg
                      viewBox="0 0 24 24"
                      class="w-4 h-4"
                      fill="none"
                      stroke="currentColor"
                      stroke-width="1.7"
                      stroke-linecap="round"
                      stroke-linejoin="round"
                    >
                      <path d="M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z" />
                      <circle cx="12" cy="12" r="2.6" />
                      <path v-if="revealed.has(f.key)" d="M4 20 20 4" />
                    </svg>
                  </button>
                </div>
              </div>

            </div>

            <!-- MOUFLON：外层只放入口，密钥表细节在二级弹窗 -->
            <div
              v-if="hasMouflon"
              class="flex items-center gap-2 rounded-xl border border-slate-200/80 bg-white px-3 py-2"
            >
              <span class="w-1 h-3.5 rounded-full bg-violet-500 shrink-0"></span>
              <span class="text-xs font-medium text-slate-700">MOUFLON 密钥</span>
              <span class="text-[11px] text-slate-400 tabular-nums">
                {{ selectedKeys.length ? `已选 ${selectedKeys.length} 条` : '使用全部' }}
              </span>
              <button
                type="button"
                class="ml-auto px-2.5 py-1 rounded-md border border-slate-300 text-[11px] text-slate-600 hover:bg-white"
                @click="mouflonOpen = true"
              >
                管理密钥
              </button>
            </div>

            <!-- 聚合平台：先登录，再按「子平台 → 房间」两级挑房间 -->
            <section
              v-if="caps?.login"
              class="rounded-xl border border-slate-200/80 overflow-hidden"
            >
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-emerald-500"></span>
                <span class="text-xs font-semibold text-slate-700">{{ platformLabel(platform) }}登录</span>
                <span
                  class="text-[11px] px-1.5 py-0.5 rounded"
                  :class="baoyuBadge.cls"
                >
                  {{ baoyuBadge.text }}
                </span>
              </div>
              <div class="flex items-center gap-2 p-3">
                <button
                  type="button"
                  class="px-2.5 py-1 rounded-md bg-emerald-600 text-white text-[11px] font-medium hover:bg-emerald-700 disabled:opacity-50"
                  :disabled="baoyuBusy !== null"
                  @click="baoyuLogin('member')"
                >
                  {{ baoyuBusy === 'member' ? '登录中…' : '账号登录' }}
                </button>
                <button
                  type="button"
                  class="px-2.5 py-1 rounded-md border border-slate-300 text-[11px] text-slate-600 hover:bg-white disabled:opacity-50"
                  :disabled="baoyuBusy !== null"
                  @click="baoyuLogin('guest')"
                >
                  {{ baoyuBusy === 'guest' ? '登录中…' : '游客登录' }}
                </button>
                <button
                  type="button"
                  class="ml-auto px-2.5 py-1 rounded-md border border-slate-300 text-[11px] text-slate-600 hover:bg-white"
                  @click="baoyuOpen = true"
                >
                  浏览房间
                </button>
              </div>
            </section>

            <!-- 二级弹窗入口：域名自检 / 子平台代理 / 该平台完整 profile -->
            <div class="flex items-center gap-2">
              <button
                type="button"
                class="flex-1 px-3 py-2 rounded-lg border border-slate-300 text-xs font-medium text-slate-600 hover:border-teal-300 hover:text-teal-700 hover:bg-teal-50/40 transition-colors"
                @click="healthOpen = true"
              >
                平台连通性
              </button>
              <button
                v-if="caps?.extra_modal"
                type="button"
                class="flex-1 px-3 py-2 rounded-lg border border-slate-300 text-xs font-medium text-slate-600 hover:border-violet-300 hover:text-violet-700 hover:bg-violet-50/40 transition-colors"
                @click="subProxyOpen = true"
              >
                子平台代理
              </button>
              <button
                type="button"
                class="flex-1 px-3 py-2 rounded-lg border border-slate-300 text-xs font-medium text-slate-600 hover:border-violet-300 hover:text-violet-700 hover:bg-violet-50/40 transition-colors"
                @click="advancedOpen = true"
              >
                高级设置
              </button>
            </div>
          </div>

          <!-- 底部 -->
          <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex justify-end gap-2 shrink-0">
            <button
              type="button"
              class="px-4 py-2 rounded-lg border border-slate-200 text-slate-600 text-sm hover:bg-slate-50"
              @click="emit('close')"
            >
              取消
            </button>
            <button
              type="button"
              class="px-4 py-2 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700 disabled:opacity-50"
              :disabled="saving"
              @click="save"
            >
              {{ saving ? '保存中…' : '保存' }}
            </button>
          </div>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
