<!-- 全局骨架：顶部横向 header + tab 导航 + 通知铃铛 + 右侧统计条。
     布局与交互沿用 girlscam（顶部而非左侧栏），导航项按 VigilRec 的 5 组 IA。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { useRoute } from 'vue-router'
import { useAppStore } from './stores/app'
import { getToken } from './api/client'
import { ui } from './stores/ui'
import ToastLayer from './components/ToastLayer.vue'
import ConfirmModal from './components/ConfirmModal.vue'
import { notifyMessageKey } from './i18n/notify'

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
let notifyTimer: ReturnType<typeof setInterval> | null = null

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

function levelLabel(lv: string): string {
  return lv === 'error' ? '错误' : lv === 'warn' ? '警告' : '提示'
}
function levelClass(lv: string): string {
  return lv === 'error'
    ? 'bg-red-100 text-red-600'
    : lv === 'warn'
      ? 'bg-amber-100 text-amber-600'
      : 'bg-slate-100 text-slate-500'
}
function fmtTime(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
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
        <span
          v-if="store.sseState === 'retrying'"
          class="flex items-center gap-1 text-amber-600"
          title="实时连接已断开，正在自动重连"
        >
          <span class="w-1.5 h-1.5 rounded-full bg-amber-500 animate-pulse"></span>重连中
        </span>
        <span>房间 <b class="text-slate-800">{{ stat.total }}</b></span>
        <span>在播 <b class="text-green-600">{{ stat.live }}</b></span>
        <span>录制 <b class="text-blue-600">{{ stat.rec }}</b></span>
        <span>重要 <b class="text-amber-600">{{ stat.imp }}</b></span>
        <span>并发上限 <b class="text-slate-800">{{ maxConcurrent }}</b></span>
      </div>

      <!-- 通知中心 -->
      <div class="relative">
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
            v-if="store.unread > 0"
            class="absolute -top-0.5 -right-0.5 min-w-[16px] h-4 px-1 rounded-full bg-red-500 text-white text-[10px] leading-4 font-bold text-center"
          >
            {{ store.unread > 99 ? '99+' : store.unread }}
          </span>
        </button>
        <div v-if="showNotify" class="fixed inset-0 z-40" @click="showNotify = false"></div>
        <div
          v-if="showNotify"
          class="card absolute right-0 mt-2 w-96 max-h-[70vh] overflow-y-auto shadow-xl border z-50"
        >
          <div
            class="flex items-center justify-between px-4 py-2.5 border-b border-slate-100 sticky top-0 bg-white"
          >
            <span class="text-sm font-semibold text-slate-700">通知</span>
            <button
              class="text-xs text-slate-500 hover:text-red-500"
              @click="store.clearNotifications()"
            >
              清空
            </button>
          </div>
          <div
            v-if="store.notifications.length === 0"
            class="px-4 py-8 text-center text-sm text-slate-500"
          >
            暂无通知
          </div>
          <div
            v-for="n in store.notifications"
            :key="n.id"
            class="px-4 py-2.5 border-b border-slate-50 last:border-0 flex items-start gap-2.5"
            :class="n.read ? 'opacity-60' : ''"
          >
            <span
              class="mt-0.5 text-[10px] font-bold px-1.5 py-0.5 rounded shrink-0"
              :class="levelClass(n.event.level)"
            >
              {{ levelLabel(n.event.level) }}
            </span>
            <div class="flex-1 min-w-0">
              <div class="text-sm text-slate-700 break-words">
                {{ notifyMessageKey(n.event.message_key) }}
              </div>
              <div class="text-[11px] text-slate-500 mt-0.5">
                {{ fmtTime(n.event.at_ms) }} · {{ n.event.category }}
              </div>
            </div>
            <button
              v-if="!n.read"
              class="text-[11px] text-blue-500 hover:text-blue-700 shrink-0"
              @click="readOne(n.id)"
            >
              已读
            </button>
          </div>
        </div>
      </div>
    </header>

    <main :class="isLogin ? '' : 'p-6 max-w-[1280px] mx-auto'">
      <RouterView />
    </main>

    <ToastLayer />
    <ConfirmModal />
  </div>
</template>
