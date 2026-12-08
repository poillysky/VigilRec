<!-- 登录页：后端启用了鉴权（`auth_enabled`）时的入口。
     访问口令 → `POST /api/auth/login` 拿 token 存本地；首次未设密码
     （`needs_setup`）走 `POST /api/auth/setup` 再登录。登录成功跳回原目标页
     （query `redirect`）或默认首页。 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { api, getToken } from '../api/client'
import { describeError, ui } from '../stores/ui'

const route = useRoute()
const router = useRouter()

const password = ref('')
const showPassword = ref(false)
const busy = ref(false)
const needsSetup = ref(false)
const enabled = ref(true)
const checked = ref(false)

onMounted(async () => {
  try {
    const s = await api.authStatus()
    // 还没设过密码（无论 enabled 与否）→ 显示"首次设置"表单，提交即启用+登录。
    needsSetup.value = !s.has_password
    enabled.value = s.enabled
    // 已启用且已有密码、当前也有 token：无需再登录，直接回目标页。
    if (s.enabled && s.has_password && getToken()) {
      await router.replace(targetAfterLogin())
      return
    }
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    checked.value = true
  }
})

function targetAfterLogin(): string {
  return (route.query.redirect as string) || '/monitor'
}

async function submit(): Promise<void> {
  if (!password.value) {
    ui.warn('请输入访问密码')
    return
  }
  busy.value = true
  try {
    if (needsSetup.value) {
      await api.authSetup(password.value)
      await api.authLogin(password.value)
      ui.ok('密码已设置并登录')
    } else {
      await api.authLogin(password.value)
      ui.ok('已登录')
    }
    password.value = ''
    await router.replace(targetAfterLogin())
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="min-h-screen flex items-center justify-center px-4 bg-slate-50">
    <div class="w-full max-w-sm bg-white rounded-2xl shadow-xl ring-1 ring-slate-900/5 overflow-hidden">
      <div class="px-6 pt-7 pb-5 border-b border-slate-100 flex items-center gap-2">
        <span class="w-2 h-2 rounded-full bg-blue-500 shadow-[0_0_0_3px_rgba(59,130,246,0.16)]"></span>
        <h1 class="text-lg font-bold text-slate-800">VigilRec</h1>
        <span class="ml-auto text-[11px] text-slate-400">{{ needsSetup ? '首次设置访问密码' : '访问需要登录' }}</span>
      </div>

      <div v-if="checked" class="px-6 py-6 flex flex-col gap-4">
        <p class="text-[12px] leading-relaxed text-slate-500">
          {{ needsSetup ? '尚未设置访问密码，输入一个新的口令即可完成初始化并登录。' : '请输入访问密码进入管理后台。' }}
        </p>
        <div class="relative">
          <input
            v-model="password"
            :type="showPassword ? 'text' : 'password'"
            placeholder="访问密码"
            autofocus
            class="w-full px-3 py-2.5 pr-10 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200"
            @keyup.enter="submit"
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
          class="w-full px-4 py-2.5 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700 disabled:opacity-50"
          :disabled="busy"
          @click="submit"
        >
          {{ busy ? '处理中…' : needsSetup ? '设置密码并登录' : '登录' }}
        </button>
      </div>

      <div v-else class="px-6 py-10 text-center text-sm text-slate-400">检查鉴权状态…</div>
    </div>
  </div>
</template>
