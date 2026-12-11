<!-- 代理出口配置（二级弹窗）。
     从设置页的「网络代理」分区里拆出来：外面只留一个全局出口输入框，
     分腿 / 认证 / 兜底 / 备份 / 期望出口 / ECH / 限流这些「偶尔才动一次、
     动了要能当场验」的东西收进弹窗。

     为什么不是内联展开：这三块加起来 12 个输入框，内联展开会把「网络与代理」
     分区撑到两屏，而用户日常只会改最上面那一个出口地址。

     保存语义是**逐字段即时提交**（与设置页一致），不是整份 PUT：
     `PUT /api/config` 收的是 `FieldUpdate{field,value,version}`，且
     `net.proxy_auth.<leg>` 的校验是「username 与 password 必须同时非空或
     同时为空」，所以认证单独走 `PUT /api/proxy/auth`。 -->
<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { api } from '../api/client'
import { useAppStore } from '../stores/app'
import { describeError, ui } from '../stores/ui'
import FieldRow from './FieldRow.vue'
import type { ProxyProbeReply, ProxyStatus } from '../api/types'

const emit = defineEmits<{ close: [] }>()

const store = useAppStore()

/** 四条腿。顺序即界面顺序：接口 → 数据面 → 浏览 → 上传。 */
const LEGS = ['api', 'cdn', 'browse', 'upload'] as const
type Leg = (typeof LEGS)[number]

const LEG_META: Record<Leg, { label: string; hint: string }> = {
  api: { label: '接口', hint: '平台接口 / 鉴权 / 签名请求' },
  cdn: { label: '数据面', hint: '清单与分片下载，流量最大' },
  browse: { label: '浏览', hint: '页面与反爬探测' },
  upload: { label: '上传', hint: '封面抓取与成品上传（Bot API / webhook 附件）' },
}

// ---------------------------------------------------------------- 读配置

function net(): Record<string, unknown> {
  const s = store.settings
  const n = s && typeof s === 'object' ? (s as Record<string, unknown>).net : undefined
  return n && typeof n === 'object' ? (n as Record<string, unknown>) : {}
}

function proxies(): Record<string, unknown> {
  const p = net().proxies
  return p && typeof p === 'object' ? (p as Record<string, unknown>) : {}
}

function str(key: string): string {
  const v = proxies()[key]
  return typeof v === 'string' ? v : ''
}

function proxyOf(leg: Leg): string {
  return str(leg)
}

function num(key: string, fallback: number): number {
  const lim = net().limits
  const o = lim && typeof lim === 'object' ? (lim as Record<string, unknown>) : {}
  const v = o[key]
  return typeof v === 'number' ? v : fallback
}

/** `net.proxy_auth.<leg>.<slot>`；后端把已存凭据吐成 `***`，显示星号会误导。 */
function authOf(leg: Leg, slot: 'username' | 'password'): string {
  const pa = net().proxy_auth
  if (!pa || typeof pa !== 'object') return ''
  const o = (pa as Record<string, unknown>)[leg]
  if (!o || typeof o !== 'object') return ''
  const v = (o as Record<string, unknown>)[slot]
  if (typeof v !== 'string') return ''
  return v === '***' ? '' : v
}

function hasAuth(leg: Leg): boolean {
  const pa = net().proxy_auth
  if (!pa || typeof pa !== 'object') return false
  const o = (pa as Record<string, unknown>)[leg]
  if (!o || typeof o !== 'object') return false
  const u = (o as Record<string, unknown>).username
  return typeof u === 'string' && u !== ''
}

function backups(): string[] {
  const b = net().proxy_backups
  return Array.isArray(b) ? b.filter((x): x is string => typeof x === 'string') : []
}

function echHosts(): string[] {
  const h = net().ech_hosts
  return Array.isArray(h) ? h.filter((x): x is string => typeof x === 'string') : []
}

// ---------------------------------------------------------------- 草稿

const draft = ref<Record<string, string>>({})
const authDraft = ref<Record<string, string>>({})
/**
 * 已切明文显示的腿（每条腿独立）。
 *
 * 三条腿可能配的是三个不同代理的密码，共用一个开关会把另外两条一起露出来。
 */
const revealed = ref<Set<string>>(new Set())
/** 按需读回的分腿密码明文，按腿缓存；不写进 authDraft（那是待提交草稿）。 */
const peeked = ref<Record<string, string>>({})
const peekBusy = ref<string | null>(null)

async function toggleReveal(leg: string): Promise<void> {
  const next = new Set(revealed.value)
  if (next.has(leg)) {
    next.delete(leg)
    revealed.value = next
    return
  }

  const key = `${leg}.password`
  const current = authDraft.value[key] ?? ''
  if (current.includes('***') && peeked.value[leg] === undefined && !peekBusy.value) {
    peekBusy.value = leg
    try {
      const r = await api.readSecret(`net.proxy_auth.${leg}.password`)
      peeked.value = { ...peeked.value, [leg]: r.value }
    } catch (e) {
      ui.err(describeError(e))
      return
    } finally {
      peekBusy.value = null
    }
  }
  next.add(leg)
  revealed.value = next
}

/** 密码框当前该显示什么：优先回读值，其次草稿（草稿是掩码时留空）。 */
function passwordValue(leg: string): string {
  if (peeked.value[leg] !== undefined) return peeked.value[leg]
  const v = authDraft.value[`${leg}.password`] ?? ''
  return v.includes('***') ? '' : v
}

/** 用户改写时丢掉旧的回读值。 */
function onPasswordInput(leg: string, value: string): void {
  if (peeked.value[leg] !== undefined) {
    const next = { ...peeked.value }
    delete next[leg]
    peeked.value = next
  }
  authDraft.value[`${leg}.password`] = value
}
const backupsDraft = ref<string[]>([])
const echDraft = ref<string[]>([])
const saving = ref('')
const testing = ref('')
const tested = ref<Record<string, ProxyProbeReply>>({})

/**
 * 把配置回填进草稿。
 *
 * 只在弹窗打开时做一次，之后不再跟随 `settings` 变化：`updateField` 成功
 * 会触发 `refreshConfig()`，若回填跟着跑，用户正在输入第二个字段时会被
 * 已提交的旧值盖回去。
 */
/** 域 Profile 只有一份（`default`）；平台级覆盖都挂在它下面。 */
const DEFAULT_PROFILE = 'default'

function hydrate(): void {
  for (const leg of LEGS) {
    draft.value[`net.proxies.${leg}`] = proxyOf(leg)
    authDraft.value[`${leg}.username`] = authOf(leg, 'username')
  }
  draft.value['net.proxies.expected_exit_loc'] = str('expected_exit_loc')
  draft.value['net.limits.per_host_rps'] = String(num('per_host_rps', 8))
  draft.value['net.limits.per_platform_rps'] = String(num('per_platform_rps', 0))
  draft.value['net.limits.global_concurrency'] = String(num('global_concurrency', 64))
  backupsDraft.value = backups()
  echDraft.value = echHosts()
  for (const platform of platformProxyRows.value) {
    for (const leg of LEGS) {
      draft.value[platformProxyPath(platform, leg)] = platformProxyOf(platform, leg)
    }
  }
}

// ---------------------------------------------------------------- 平台独立出口

/**
 * 平台级代理覆盖（`profiles.<id>.platform_proxies.<平台>.<腿>`）。
 *
 * 与上面三条腿的关系：三条腿是**全局默认出口**，这里配的是**某平台单独走
 * 另一条出口**——接口走住宅代理、分片走大带宽机房是真实场景（22§2.2）。
 * 空串 = 该腿不覆盖，回落全局。
 *
 * 为什么不放在「平台配置」页：那里一页七个字段已经够长，而改代理这件事
 * 用户的心理入口是「网络代理」。同一件事只在一个人口出现，避免两处都能改
 * 导致「我改了这个怎么没生效」。
 */
const platformProxyRows = computed<string[]>(() => {
  const s = store.settings as Record<string, unknown> | null
  if (!s) return []
  const profs = s.profiles as Record<string, unknown> | undefined
  const def = profs?.[DEFAULT_PROFILE] as Record<string, unknown> | undefined
  const pp = def?.platform_proxies as Record<string, unknown> | undefined
  const cfgPlats = s.platforms_cfg as Record<string, unknown> | undefined
  const names = new Set<string>(Object.keys(pp ?? {}))
  for (const k of Object.keys(cfgPlats ?? {})) names.add(k)
  // 平台矩阵里的平台都列出来（哪怕还没在 platforms_cfg 里出现过），
  // 否则「想给抖音单独配出口」时得先随便改一次抖音配置才有这一行。
  for (const p of store.platforms) {
    if ((p.kind ?? 'platform') === 'platform') names.add(p.id)
  }
  return [...names].filter((n) => n !== 'generic').sort()
})

function platformName(id: string): string {
  const p = store.platforms.find((x) => x.id === id)
  return p?.name || id
}

function platformProxyOf(platform: string, leg: Leg): string {
  const s = store.settings as Record<string, unknown> | null
  const profs = s?.profiles as Record<string, unknown> | undefined
  // 平台 profile 优先；老配置只在 `default` 下写过这一项，回退读它保证升级后
  // 打开弹窗仍能看到原来的出口，而不是一片空白。
  for (const id of [platform, DEFAULT_PROFILE]) {
    const prof = profs?.[id] as Record<string, unknown> | undefined
    const pp = prof?.platform_proxies as Record<string, unknown> | undefined
    const row = pp?.[platform] as Record<string, unknown> | undefined
    const v = row?.[leg]
    if (typeof v === 'string' && v !== '') return v
  }
  return ''
}

// 首次回填：必须放在 `platformProxyRows` / `platformProxyOf` 等被依赖项**声明之后**，
// 否则 `immediate: true` 会在 setup 阶段同步触发 hydrate()，而那时这些 `const`
// 还处于暂时性死区（TDZ），抛 ReferenceError 直接让整个组件 setup 失败、弹窗渲染不出来。
// `onMounted` 里也会再 hydrate 一次，这里保留 watcher 只兜「settings 晚于挂载到达」的情况。
watch(
  () => store.settings,
  (cfg) => {
    if (cfg && !Object.keys(draft.value).length) hydrate()
  },
  { immediate: true },
)

/**
 * 平台级代理的配置路径。
 *
 * 每个平台一份完整 profile，所以抖音的出口写在 `profiles.douyin.platform_proxies.douyin`
 * 里，而不是继续堆在 `profiles.default` 下——房间已按平台解析 profile，写 default
 * 只会在启动时被拷贝一次，之后改动不再生效。
 */
function platformProxyPath(platform: string, leg: Leg): string {
  return `profiles.${platform}.platform_proxies.${platform}.${leg}`
}

/** 平台级代理走 `PUT /api/config` 单字段写，不需要原子对（没有成对约束）。 */
async function commitPlatformProxy(platform: string, leg: Leg): Promise<void> {
  const field = platformProxyPath(platform, leg)
  const raw = (draft.value[field] ?? '').trim()
  if (String(readPath(field) ?? '') === raw) return
  saving.value = field
  try {
    await store.updateField(field, raw)
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

// ---------------------------------------------------------------- 提交

/** 提交一个字符串字段（空串也算合法值：清空代理 = 直连）。 */
async function commitStr(field: string, fallback = ''): Promise<void> {
  const raw = draft.value[field]
  const value = (raw === undefined ? fallback : raw).trim()
  const current = readPath(field)
  if (String(current ?? '') === value) return
  saving.value = field
  try {
    await store.updateField(field, value)
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

/** 提交一个整数字段；非数字直接退回（不静默写 0，那会改掉用户原值）。 */
async function commitNum(field: string): Promise<void> {
  const raw = (draft.value[field] ?? '').trim()
  if (!/^\d+$/.test(raw)) {
    ui.warn('请填非负整数')
    draft.value[field] = String(readPath(field) ?? 0)
    return
  }
  const value = Number(raw)
  if (readPath(field) === value) return
  saving.value = field
  try {
    await store.updateField(field, value)
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

/** 按点号路径读当前配置值，用来判「改没改」。 */
function readPath(field: string): unknown {
  const parts = field.split('.')
  let cur: unknown = store.settings
  for (const p of parts) {
    if (!cur || typeof cur !== 'object') return undefined
    cur = (cur as Record<string, unknown>)[p]
  }
  return cur
}

/**
 * 保存某腿认证。
 *
 * 走 `PUT /api/proxy/auth` 而不是两次 `updateField`：后者的校验是
 * 「username 与 password 必须同时非空或同时为空」，单字段写永远被拒。
 * 都留空 = 清除该腿认证。
 */
async function saveAuth(leg: Leg): Promise<void> {
  const u = (authDraft.value[`${leg}.username`] ?? '').trim()
  const p = authDraft.value[`${leg}.password`] ?? ''
  if (!u && !p) {
    // 都空 = 清除
  } else if (!u || !p) {
    ui.warn('用户名与密码要同时填')
    return
  }
  saving.value = `auth.${leg}`
  try {
    await api.proxyAuth(leg, u, p)
    ui.ok(`${LEG_META[leg].label} 认证已保存`)
    authDraft.value[`${leg}.password`] = ''
    await Promise.all([store.refreshConfig(), loadProxy()])
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

/** 备份代理整体提交（数组是单个字段，不能逐行 commitStr）。 */
async function commitBackups(): Promise<void> {
  const next = backupsDraft.value.map((x) => x.trim()).filter(Boolean)
  if (JSON.stringify(next) === JSON.stringify(backups())) return
  saving.value = 'net.proxy_backups'
  try {
    await store.updateField('net.proxy_backups', next)
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

/** ECH 借用域名整体提交。 */
async function commitEch(): Promise<void> {
  const next = echDraft.value.map((x) => x.trim()).filter(Boolean)
  if (JSON.stringify(next) === JSON.stringify(echHosts())) return
  saving.value = 'net.ech_hosts'
  try {
    await store.updateField('net.ech_hosts', next)
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    saving.value = ''
  }
}

// ---------------------------------------------------------------- 探测

const proxy = ref<ProxyStatus | null>(null)

async function loadProxy(): Promise<void> {
  try {
    proxy.value = await api.proxyStatus()
  } catch {
    proxy.value = null
  }
}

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

/** 真实发一次请求。走的是**已保存**的配置，不是草稿。 */
async function testLeg(leg: Leg): Promise<void> {
  testing.value = leg
  try {
    const r = await api.proxyTest(leg)
    tested.value = { ...tested.value, [leg]: r }
    if (r.ok) {
      const loc = r.exit_loc ? ` · 出口 ${r.exit_loc}` : ''
      ui.ok(`${LEG_META[leg].label} 通 · ${r.latency_ms}ms${loc}`)
    } else {
      ui.err(`${LEG_META[leg].label} 不通：${r.hint || failureLabel(r.failure)}`)
    }
    await loadProxy()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    testing.value = ''
  }
}

const proxyBad = computed(() => (proxy.value?.degraded_total ?? 0) > 0)

onMounted(() => {
  hydrate()
  void loadProxy()
})
</script>

<template>
  <Teleport to="body">
    <div
      class="fixed inset-0 z-[80] bg-slate-900/40 backdrop-blur-[2px] px-4 flex items-center justify-center"
      @click.self="emit('close')"
    >
      <div
        class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-2xl max-h-[85vh] flex flex-col overflow-hidden"
      >
        <!-- 头 -->
        <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2">
          <span class="w-2 h-2 rounded-full bg-indigo-500"></span>
          <h3 class="text-base font-semibold text-slate-800">代理出口</h3>
          <span
            v-if="proxy"
            class="text-[11px] px-1.5 py-0.5 rounded-full"
            :class="proxyBad ? 'bg-amber-50 text-amber-600' : 'bg-emerald-50 text-emerald-600'"
          >
            {{ proxy.legs.length }} 条腿 · 降级 {{ proxy.degraded_total }}
          </span>
          <button
            type="button"
            class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
            @click="emit('close')"
          >
            ×
          </button>
        </div>

        <div class="flex-1 overflow-auto px-5 py-3">
          <!-- 三条腿：地址 + 认证 + 探测，一行一腿 -->
          <div class="flex flex-col gap-3">
            <div
              v-for="leg in LEGS"
              :key="leg"
              class="rounded-xl border border-slate-200/80 bg-white px-4 py-3"
            >
              <!-- 头部：状态点 + 名称 + 副说明 + 探测结果（右） -->
              <div class="flex items-center gap-2 mb-2.5">
                <span
                  class="w-1.5 h-1.5 rounded-full shrink-0"
                  :class="
                    tested[leg]
                      ? tested[leg].ok
                        ? 'bg-emerald-500'
                        : 'bg-red-500'
                      : (proxy?.legs.find((l) => l.leg === leg)?.degraded ?? 0) > 0
                        ? 'bg-amber-500'
                        : 'bg-slate-300'
                  "
                ></span>
                <span class="text-[13px] font-semibold text-slate-800 shrink-0">{{ LEG_META[leg].label }}</span>
                <span class="text-[11px] text-slate-400 truncate">{{ LEG_META[leg].hint }}</span>
                <span
                  v-if="hasAuth(leg)"
                  class="text-[10px] px-1.5 py-[1px] rounded-full bg-emerald-50 text-emerald-600 shrink-0"
                >
                  认证已设
                </span>
                <span
                  v-if="tested[leg]"
                  class="ml-auto text-[11px] tabular-nums shrink-0 font-medium"
                  :class="tested[leg].ok ? 'text-emerald-600' : 'text-red-600'"
                >
                  {{ tested[leg].ok ? `${tested[leg].latency_ms}ms` : failureLabel(tested[leg].failure) }}
                  <template v-if="tested[leg].exit_ip"> · {{ tested[leg].exit_ip }}</template>
                  <template v-if="tested[leg].exit_loc"> · {{ tested[leg].exit_loc }}</template>
                </span>
              </div>

              <!-- 地址行：URL 输入（占满）+ 探测按钮（等高对齐） -->
              <div class="flex items-stretch gap-2">
                <input
                  class="cfgtext flex-1 min-w-0"
                  placeholder="http://127.0.0.1:7890（留空 = 直连）"
                  :value="draft[`net.proxies.${leg}`] ?? ''"
                  @input="draft[`net.proxies.${leg}`] = ($event.target as HTMLInputElement).value"
                  @blur="commitStr(`net.proxies.${leg}`)"
                  @keyup.enter="commitStr(`net.proxies.${leg}`)"
                />
                <button
                  type="button"
                  class="shrink-0 px-3 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50 flex items-center justify-center"
                  :disabled="testing === leg"
                  @click="testLeg(leg)"
                >
                  {{ testing === leg ? '探测中…' : '探测' }}
                </button>
              </div>

              <!-- 认证行：标签 + 用户名 + 密码（等分）+ 显示/保存 -->
              <div class="flex items-center gap-2 mt-2">
                <span class="text-[11px] text-slate-500 w-8 shrink-0">认证</span>
                <input
                  class="cfgtext flex-1 min-w-0"
                  placeholder="用户名"
                  :value="authDraft[`${leg}.username`] ?? ''"
                  @input="authDraft[`${leg}.username`] = ($event.target as HTMLInputElement).value"
                />
                <div class="relative flex-1 min-w-0 flex items-center">
                  <input
                    class="cfgtext pr-8 flex-1 min-w-0"
                    :type="revealed.has(leg) ? 'text' : 'password'"
                    :placeholder="hasAuth(leg) ? '已设置，留空不改' : '密码'"
                    :value="passwordValue(leg)"
                    @input="onPasswordInput(leg, ($event.target as HTMLInputElement).value)"
                    @keyup.enter="saveAuth(leg)"
                  />
                  <button
                    :disabled="peekBusy === leg"
                    type="button"
                    class="absolute right-1 top-1/2 -translate-y-1/2 w-6 h-6 flex items-center justify-center rounded text-slate-400 hover:text-slate-700 hover:bg-slate-100 disabled:opacity-50"
                    :title="revealed.has(leg) ? '隐藏' : '显示'"
                    @click="toggleReveal(leg)"
                  >
                    <svg viewBox="0 0 24 24" class="w-3.5 h-3.5" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
                      <path d="M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z" />
                      <circle cx="12" cy="12" r="2.6" />
                      <path v-if="revealed.has(leg)" d="M4 20 20 4" />
                    </svg>
                  </button>
                </div>
                <button
                  type="button"
                  class="w-8 h-8 shrink-0 rounded-lg border border-slate-200 text-slate-500 hover:text-blue-600 hover:border-blue-300 hover:bg-blue-50 flex items-center justify-center disabled:opacity-50"
                  title="保存该腿认证"
                  :disabled="saving === `auth.${leg}`"
                  @click="saveAuth(leg)"
                >
                  <svg viewBox="0 0 24 24" class="w-4 h-4" fill="none" stroke="currentColor" stroke-width="2">
                    <path d="M5 13l4 4L19 7" />
                  </svg>
                </button>
              </div>

              <div v-if="tested[leg] && !tested[leg].ok" class="text-[11px] text-red-500 mt-2 pl-9">
                {{ tested[leg].hint }}
              </div>
            </div>
          </div>

          <!-- 平台独立出口 -->
          <section
            v-if="platformProxyRows.length"
            class="mt-4 rounded-xl border border-slate-200/80 overflow-hidden"
          >
            <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
              <span class="w-1 h-3.5 rounded-full bg-indigo-500"></span>
              <span class="text-xs font-semibold text-slate-700">平台独立出口</span>
            </div>
            <div class="px-4">
              <div class="flex items-center gap-2 py-2 border-b border-slate-100">
                <span class="flex-1 text-[11px] text-slate-500">
                  留空 = 该腿跟随上面的全局出口。用于「接口走住宅、分片走机房」这类分平台分流。
                </span>
              </div>
              <div v-for="p in platformProxyRows" :key="p" class="py-2.5 border-b border-slate-100 last:border-0">
                <div class="text-[12px] font-medium text-slate-700 mb-1.5">{{ platformName(p) }}</div>
                <div class="grid grid-cols-4 gap-1.5">
                  <input
                    v-for="leg in LEGS"
                    :key="leg"
                    class="cfgtext"
                    :placeholder="LEG_META[leg].label"
                    :value="draft[platformProxyPath(p, leg)] ?? ''"
                    @input="
                      draft[platformProxyPath(p, leg)] = ($event.target as HTMLInputElement).value
                    "
                    @blur="commitPlatformProxy(p, leg)"
                    @keyup.enter="commitPlatformProxy(p, leg)"
                  />
                </div>
              </div>
            </div>
          </section>

          <!-- 兜底 / 备份 -->
          <section class="mt-4 rounded-xl border border-slate-200/80 overflow-hidden">
            <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
              <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
              <span class="text-xs font-semibold text-slate-700">故障切换</span>
            </div>
            <div class="px-4">
              <div class="flex items-start gap-4 py-2.5 border-b border-slate-100">
                <div class="flex-1 min-w-0 pt-1.5">
                  <span class="text-[13px] font-medium text-slate-700">备份代理</span>
                  <span class="ml-1.5 text-[11px] text-slate-500">{{ backupsDraft.length }} 条</span>
                </div>
                <div class="shrink-0 w-[300px] flex flex-col gap-1.5">
                  <div v-for="(b, i) in backupsDraft" :key="i" class="flex items-center gap-1.5">
                    <input
                      class="cfgtext"
                      placeholder="socks5://127.0.0.1:1081"
                      :value="b"
                      @input="
                        backupsDraft = backupsDraft.map((x, k) =>
                          k === i ? ($event.target as HTMLInputElement).value : x,
                        )
                      "
                      @blur="commitBackups"
                      @keyup.enter="commitBackups"
                    />
                    <button
                      type="button"
                      class="w-7 h-7 shrink-0 rounded-md text-slate-500 hover:text-red-600 hover:bg-red-50 flex items-center justify-center"
                      @click="backupsDraft = backupsDraft.filter((_, k) => k !== i); commitBackups()"
                    >
                      <svg viewBox="0 0 24 24" class="w-3.5 h-3.5" fill="none" stroke="currentColor" stroke-width="2">
                        <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6" />
                      </svg>
                    </button>
                  </div>
                  <button
                    type="button"
                    class="self-start inline-flex items-center gap-1 px-2.5 py-1 rounded-lg border border-dashed border-slate-300 text-[11px] font-medium text-slate-500 hover:border-blue-400 hover:text-blue-600 hover:bg-blue-50/40 transition-colors"
                    @click="backupsDraft = [...backupsDraft, '']"
                  >
                    <svg viewBox="0 0 24 24" class="w-3 h-3" fill="none" stroke="currentColor" stroke-width="2.5">
                      <path d="M12 5v14M5 12h14" />
                    </svg>
                    加一条
                  </button>
                </div>
              </div>

              <FieldRow label="期望出口地区">
                <input
                  class="cfgtext"
                  placeholder="US（留空 = 不校验）"
                  :value="draft['net.proxies.expected_exit_loc'] ?? ''"
                  @input="
                    draft['net.proxies.expected_exit_loc'] = ($event.target as HTMLInputElement).value
                  "
                  @blur="commitStr('net.proxies.expected_exit_loc')"
                  @keyup.enter="commitStr('net.proxies.expected_exit_loc')"
                />
              </FieldRow>
            </div>
          </section>

          <!-- ECH -->
          <section class="mt-4 rounded-xl border border-slate-200/80 overflow-hidden">
            <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
              <span class="w-1 h-3.5 rounded-full bg-sky-500"></span>
              <span class="text-xs font-semibold text-slate-700">ECH 借用</span>
            </div>
            <div class="px-4">
              <div class="flex items-start gap-4 py-2.5">
                <div class="flex-1 min-w-0 pt-1.5">
                  <span class="text-[13px] font-medium text-slate-700">ECH 借用域名</span>
                  <span class="ml-1.5 text-[11px] text-slate-500">{{ echDraft.length }} 条</span>
                </div>
                <div class="shrink-0 w-[300px] flex flex-col gap-1.5">
                  <div v-for="(h, i) in echDraft" :key="i" class="flex items-center gap-1.5">
                    <input
                      class="cfgtext"
                      placeholder="stripchat.com"
                      :value="h"
                      @input="
                        echDraft = echDraft.map((x, k) =>
                          k === i ? ($event.target as HTMLInputElement).value : x,
                        )
                      "
                      @blur="commitEch"
                      @keyup.enter="commitEch"
                    />
                    <button
                      type="button"
                      class="w-7 h-7 shrink-0 rounded-md text-slate-500 hover:text-red-600 hover:bg-red-50 flex items-center justify-center"
                      @click="echDraft = echDraft.filter((_, k) => k !== i); commitEch()"
                    >
                      <svg viewBox="0 0 24 24" class="w-3.5 h-3.5" fill="none" stroke="currentColor" stroke-width="2">
                        <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6" />
                      </svg>
                    </button>
                  </div>
                  <button
                    type="button"
                    class="self-start inline-flex items-center gap-1 px-2.5 py-1 rounded-lg border border-dashed border-slate-300 text-[11px] font-medium text-slate-500 hover:border-blue-400 hover:text-blue-600 hover:bg-blue-50/40 transition-colors"
                    @click="echDraft = [...echDraft, '']"
                  >
                    <svg viewBox="0 0 24 24" class="w-3 h-3" fill="none" stroke="currentColor" stroke-width="2.5">
                      <path d="M12 5v14M5 12h14" />
                    </svg>
                    加一条
                  </button>
                </div>
              </div>
            </div>
          </section>

          <!-- 限流 -->
          <section class="mt-4 mb-4 rounded-xl border border-slate-200/80 overflow-hidden">
            <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
              <span class="w-1 h-3.5 rounded-full bg-rose-500"></span>
              <span class="text-xs font-semibold text-slate-700">限流</span>
            </div>
            <div class="px-4">
              <FieldRow label="每 host 每秒请求">
                <input
                  class="cfgnum"
                  type="number"
                  min="1"
                  :value="draft['net.limits.per_host_rps'] ?? ''"
                  @input="
                    draft['net.limits.per_host_rps'] = ($event.target as HTMLInputElement).value
                  "
                  @blur="commitNum('net.limits.per_host_rps')"
                  @keyup.enter="commitNum('net.limits.per_host_rps')"
                />
              </FieldRow>
              <FieldRow label="平台分组 RPS">
                <input
                  class="cfgnum"
                  type="number"
                  min="0"
                  :value="draft['net.limits.per_platform_rps'] ?? ''"
                  @input="
                    draft['net.limits.per_platform_rps'] = ($event.target as HTMLInputElement).value
                  "
                  @blur="commitNum('net.limits.per_platform_rps')"
                  @keyup.enter="commitNum('net.limits.per_platform_rps')"
                />
              </FieldRow>
              <FieldRow label="全局并发上限">
                <input
                  class="cfgnum"
                  type="number"
                  min="1"
                  :value="draft['net.limits.global_concurrency'] ?? ''"
                  @input="
                    draft['net.limits.global_concurrency'] = ($event.target as HTMLInputElement).value
                  "
                  @blur="commitNum('net.limits.global_concurrency')"
                  @keyup.enter="commitNum('net.limits.global_concurrency')"
                />
              </FieldRow>
            </div>
          </section>
        </div>

        <!-- 底 -->
        <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex items-center gap-2 shrink-0">
          <span class="text-[11px] text-slate-500">改完即时生效，不需要重启</span>
          <button
            type="button"
            class="ml-auto px-4 py-1.5 rounded-lg bg-slate-100 text-slate-700 text-sm font-medium hover:bg-slate-200"
            @click="emit('close')"
          >
            完成
          </button>
        </div>
      </div>
    </div>
  </Teleport>
</template>
