<!-- 全局骨架：顶部横向 header + tab 导航 + 通知铃铛 + 右侧统计条。
     布局与交互沿用 girlscam（顶部而非左侧栏），导航项按 VigilRec 的 5 组 IA。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRoute } from 'vue-router'
import { useAppStore } from './stores/app'
import { getToken } from './api/client'
import { ui } from './stores/ui'
import ToastLayer from './components/ToastLayer.vue'
import ConfirmModal from './components/ConfirmModal.vue'
import { notifyMessageKey } from './i18n/notify'
import type { BusEvent } from './api/types'

const store = useAppStore()
const route = useRoute()

// 登录页是全屏独立布局：不显示顶部导航骨架，也不做首屏数据拉取/SSE。
const isLogin = computed(() => route.name === 'login')

const tabs = [
  { key: 'monitor', label: '监控列表' },
  { key: 'files', label: '文件管理' },
  { key: 'logs', label: '日志与通知' },
  { key: 'settings', label: '系统设置' },
]

const showNotify = ref(false)
const notifyRoot = ref<HTMLElement | null>(null)
let notifyTimer: ReturnType<typeof setInterval> | null = null

/** 通知面板只展示错误：提示/警告属于过程信息，不该占用告警入口。 */
const errorNotifications = computed(() =>
  store.notifications.filter((n) => n.event.level === 'error'),
)
/** 角标也只统计未读错误，与面板内容一致。 */
const errorUnread = computed(() => errorNotifications.value.filter((n) => !n.read).length)

/**
 * 点击通知面板以外的任意位置即关闭。
 *
 * 不能再用 `fixed inset-0` 遮罩：header 有 `backdrop-blur`，它会让 fixed 子元素
 * 以 header 为包含块，遮罩只盖住 header 自身，点页面其它区域关不掉。
 */
function onDocPointerDown(e: Event): void {
  if (!showNotify.value) return
  const el = notifyRoot.value
  if (el && e.target instanceof Node && el.contains(e.target)) return
  showNotify.value = false
}
onMounted(() => document.addEventListener('mousedown', onDocPointerDown))

const stat = computed(() => {
  const rooms = store.rooms
  let live = 0
  let rec = 0
  let imp = 0
  for (const r of rooms) {
    if (r.important) imp += 1
    if (r.runtime?.live_status === 'live') live += 1
    if (r.runtime?.state === 'Recording') rec += 1
  }
  return { total: rooms.length, live, rec, imp }
})

const maxConcurrent = computed(() => {
  const rec = (store.settings.recorder ?? {}) as Record<string, unknown>
  const v = rec.max_concurrent
  return typeof v === 'number' ? v : '-'
})

async function toggleNotify(): Promise<void> {
  showNotify.value = !showNotify.value
  if (showNotify.value) {
    await store.refreshNotifications().catch(() => {})
    if (store.unread > 0) await store.markAllRead().catch(() => {})
  }
}

async function readOne(id: string): Promise<void> {
  await store.markRead([id]).catch(() => {})
}

function fmtTime(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

/**
 * 从事件 detail 里抽出一段「人话」的具体描述，接在固定文案后面。
 *
 * 后端 `BusEvent.detail` 里通常带 `detail`（具体原因，如「にゃん 分片不可播放
 * （0 字节、认不出容器）…」）。只显示固定键文案（如「不可恢复错误」）会让用户
 * 完全看不出到底哪出问题；这里把具体描述补上。取 `detail`/`message`/`reason`/`error`
 * 中第一个非空串；都没有则返回空串（前端只显示标题）。
 */
function notifyDetail(n: { event: BusEvent }): string {
  const d = n.event.detail ?? {}
  for (const k of ['detail', 'message', 'reason', 'error']) {
    const v = d[k]
    if (typeof v === 'string' && v.trim()) return v.trim()
  }
  return ''
}

/** 进入业务页：连 SSE + 拉首屏 + 启通知轮询。幂等（重复调用由 store.connect 内部去重）。 */
async function bootBusiness(): Promise<void> {
  // 刷新页面时与路由守卫有竞态：守卫是异步查 authStatus 才决定跳不跳 /login，而本
  // watch 是同步 immediate 触发的。若此刻本地没 token（未登录或 token 被清），先别
  // 发请求——否则 /api/events、/api/app_state 会带空 token 抢跑成 401。等守卫把用户
  // 送去登录页，登录成功后 isLogin 变 false 会再次触发本函数（那时已有 token）。
  if (!getToken()) return
  store.connect()
  await store.refreshAll().catch((e) => {
    ui.toast('初始化失败: ' + (e as Error).message, 'error')
  })
  if (!notifyTimer) {
    notifyTimer = setInterval(() => {
      void store.refreshNotifications().catch(() => {})
    }, 12000)
  }
}

/** 回到登录页/未认证：断开 SSE、停轮询，避免带着无效 token 反复 401。 */
function teardownBusiness(): void {
  store.disconnect()
  if (notifyTimer) {
    clearInterval(notifyTimer)
    notifyTimer = null
  }
}

// App 是挂载一次的根组件：登录页 → 业务页的切换不会重新 mount，`onMounted` 也只跑
// 一次。所以用 `watch(isLogin, immediate)` 来驱动"连/断"，否则从登录页登录成功后
// SSE 与首屏数据永远不会被触发（表现为 /api/events、/api/app_state 401 后彻底死掉）。
watch(
  isLogin,
  (login) => {
    if (login) teardownBusiness()
    else void bootBusiness()
  },
  { immediate: true },
)

onBeforeUnmount(() => {
  document.removeEventListener('mousedown', onDocPointerDown)
  teardownBusiness()
})
</script>

<template>
  <div class="min-h-full">
    <header
      v-if="!isLogin"
      class="bg-white/90 backdrop-blur-md border-b border-slate-200/80 shadow-[0_1px_2px_rgba(16,24,40,0.04)] px-6 py-3 flex items-center gap-6 flex-wrap sticky top-0 z-30"
    >
      <h1 class="flex items-center gap-2 text-lg font-bold text-slate-800">
        <span class="w-2 h-2 rounded-full bg-blue-500 shadow-[0_0_0_3px_rgba(59,130,246,0.16)]"></span>
        VigilRec
      </h1>
      <nav class="flex gap-1">
        <router-link
          v-for="t in tabs"
          :key="t.key"
          :to="'/' + t.key"
          class="px-4 py-1.5 rounded-lg text-sm font-medium transition-all"
          :class="
            route.path === '/' + t.key
              ? 'bg-white text-blue-600 shadow-[0_1px_3px_rgba(16,24,40,0.10)] ring-1 ring-blue-100'
              : 'text-slate-500 hover:text-slate-800 hover:bg-white/70'
          "
        >
          {{ t.label }}
        </router-link>
      </nav>

      <div class="ml-auto flex gap-4 text-sm text-slate-500">
        <!-- 实时连接状态：`retrying` 会自动重连（含心跳看门狗触发），
             `closed` 是 401/主动关闭，需要人工刷新。`open` 时不占位。 -->
        <span
          v-if="store.sseState === 'retrying' || store.sseState === 'closed'"
          class="flex items-center gap-1"
          :class="store.sseState === 'retrying' ? 'text-amber-600' : 'text-red-600'"
          :title="
            store.sseDetail ||
            (store.sseState === 'retrying'
              ? '实时连接已断开，正在自动重连'
              : '实时连接已关闭，请刷新页面')
          "
        >
          <span
            class="w-1.5 h-1.5 rounded-full"
            :class="store.sseState === 'retrying' ? 'bg-amber-500 animate-pulse' : 'bg-red-500'"
          ></span>
          {{ store.sseState === 'retrying' ? '重连中' : '实时连接已断开' }}
        </span>
        <span>房间 <b class="text-slate-800">{{ stat.total }}</b></span>
        <span>在播 <b class="text-green-600">{{ stat.live }}</b></span>
        <span>录制 <b class="text-blue-600">{{ stat.rec }}</b></span>
        <span>重要 <b class="text-amber-600">{{ stat.imp }}</b></span>
        <span>并发上限 <b class="text-slate-800">{{ maxConcurrent }}</b></span>
      </div>

      <!-- 通知中心 -->
      <div ref="notifyRoot" class="relative">
        <button
          class="relative w-8 h-8 rounded-lg flex items-center justify-center text-slate-500 hover:text-slate-800 hover:bg-slate-50 transition-colors"
          title="通知"
          @click="toggleNotify"
        >
          <svg
            viewBox="0 0 24 24"
            class="w-5 h-5"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
          >
            <path
              stroke-linecap="round"
              stroke-linejoin="round"
              d="M15 17h5l-1.4-1.4A2 2 0 0118 14.2V11a6 6 0 10-12 0v3.2a2 2 0 01-.6 1.4L4 17h5m6 0a3 3 0 11-6 0"
            />
          </svg>
          <span
            v-if="errorUnread > 0"
            class="absolute -top-0.5 -right-0.5 min-w-[16px] h-4 px-1 rounded-full bg-red-500 text-white text-[10px] leading-4 font-bold text-center"
          >
            {{ errorUnread > 99 ? '99+' : errorUnread }}
          </span>
        </button>
        <Transition name="notify-pop">
          <div
            v-if="showNotify"
            class="absolute right-0 z-50 mt-2 w-[380px] max-w-[calc(100vw-2rem)] overflow-hidden rounded-xl border border-slate-200/80 bg-white shadow-[0_16px_40px_-16px_rgba(15,23,42,0.28)] ring-1 ring-black/[0.03]"
          >
            <!-- 头部：图标 + 标题 + 未读错误数 + 清空 -->
            <div class="flex items-center gap-2 border-b border-slate-100 px-4 py-3">
              <span class="flex h-6 w-6 shrink-0 items-center justify-center rounded-lg bg-red-50">
                <svg
                  viewBox="0 0 24 24"
                  class="h-3.5 w-3.5 text-red-500"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2"
                >
                  <path
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    d="M12 9v4m0 4h.01M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"
                  />
                </svg>
              </span>
              <span class="text-sm font-semibold text-slate-800">错误通知</span>
              <span
                v-if="errorUnread > 0"
                class="rounded-full bg-red-50 px-1.5 py-0.5 text-[11px] font-semibold text-red-600"
              >
                {{ errorUnread > 99 ? '99+' : errorUnread }}
              </span>
              <button
                class="ml-auto text-xs text-slate-400 transition-colors hover:text-red-600"
                @click="store.clearNotifications()"
              >
                清空
              </button>
            </div>
            <!-- 空态 -->
            <div
              v-if="errorNotifications.length === 0"
              class="flex flex-col items-center gap-2 px-4 py-10 text-center"
            >
              <span class="flex h-10 w-10 items-center justify-center rounded-full bg-emerald-50">
                <svg
                  viewBox="0 0 24 24"
                  class="h-5 w-5 text-emerald-500"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2"
                >
                  <path stroke-linecap="round" stroke-linejoin="round" d="m5 13 4 4L19 7" />
                </svg>
              </span>
              <span class="text-sm text-slate-600">暂无错误</span>
              <span class="text-[11px] text-slate-400">录制与探测正常</span>
            </div>
            <!-- 错误列表：未读左侧红条，hover 显示「已读」 -->
            <div v-else class="notify-list max-h-[min(70vh,560px)] overflow-y-auto">
              <div
                v-for="n in errorNotifications"
                :key="n.id"
                class="group relative flex items-start gap-3 border-b border-slate-50 px-4 py-3 transition-colors last:border-0 hover:bg-slate-50/70"
                :class="n.read ? 'opacity-55' : ''"
              >
                <span
                  class="absolute bottom-3 left-0 top-3 w-[3px] rounded-full"
                  :class="n.read ? 'bg-transparent' : 'bg-red-500'"
                ></span>
                <span
                  class="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-full bg-red-50"
                >
                  <svg
                    viewBox="0 0 24 24"
                    class="h-3.5 w-3.5 text-red-500"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                  >
                    <path stroke-linecap="round" stroke-linejoin="round" d="M12 8v5m0 3h.01" />
                    <circle cx="12" cy="12" r="9" />
                  </svg>
                </span>
                <div class="min-w-0 flex-1">
                  <div class="break-words text-sm leading-5 text-slate-700">
                    {{ notifyMessageKey(n.event.message_key) }}
                  </div>
                  <div
                    v-if="notifyDetail(n)"
                    class="mt-1 break-words text-[12.5px] leading-5 text-slate-500"
                  >
                    {{ notifyDetail(n) }}
                  </div>
                  <div class="mt-1 flex items-center gap-1.5 text-[11px] text-slate-400">
                    <span class="truncate">{{ n.event.category }}</span>
                    <span class="h-0.5 w-0.5 shrink-0 rounded-full bg-slate-300"></span>
                    <span class="shrink-0">{{ fmtTime(n.event.at_ms) }}</span>
                  </div>
                </div>
                <button
                  v-if="!n.read"
                  class="shrink-0 text-[11px] text-blue-500 opacity-0 transition-opacity hover:text-blue-700 group-hover:opacity-100"
                  @click="readOne(n.id)"
                >
                  已读
                </button>
              </div>
            </div>
          </div>
        </Transition>
      </div>
    </header>

    <main :class="isLogin ? '' : 'p-6 max-w-[1280px] mx-auto'">
      <RouterView />
    </main>

    <ToastLayer />
    <ConfirmModal />
  </div>
</template>

<style scoped>
/* 通知弹窗进出场：轻微下移 + 缩放，避免生硬出现。 */
.notify-pop-enter-active,
.notify-pop-leave-active {
  transition:
    opacity 0.16s ease,
    transform 0.16s ease;
}
.notify-pop-enter-from,
.notify-pop-leave-to {
  opacity: 0;
  transform: translateY(-6px) scale(0.98);
}

/* 错误列表滚动条收细，避免默认滚动条压住右侧圆角。 */
.notify-list::-webkit-scrollbar {
  width: 6px;
}
.notify-list::-webkit-scrollbar-thumb {
  border-radius: 9999px;
  background: rgb(203 213 225);
}
.notify-list::-webkit-scrollbar-track {
  background: transparent;
}
</style>
