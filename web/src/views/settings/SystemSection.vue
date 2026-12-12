<!-- 系统与运维（E-01）：告警渠道 / 指标导出 / 鉴权三块。 -->
<script setup lang="ts">
import { onMounted, ref, watch } from 'vue'
import FieldRow from '../../components/FieldRow.vue'
import SelDropdown from '../../components/SelDropdown.vue'
import SwToggle from '../../components/SwToggle.vue'
import { api } from '../../api/client'
import { describeError, ui } from '../../stores/ui'
import { resetAuthCache } from '../../router'
import { useAppStore } from '../../stores/app'
import { useConfigForm } from './useConfigForm'

const props = defineProps<{
  /** 当前分区 id：用于在切到告警页时同步一次表单。 */
  sec: string
  /** 后端鉴权是否已启用（父页面从 /api/info 取）。 */
  authEnabled: boolean
  /** 告警渠道摘要与发送中状态（运行态归父页面，概览页也在用）。 */
  alertSub: string
  alertBusy: boolean
  /** 是否已有渠道可测试。 */
  canTest: boolean
}>()
const emit = defineEmits<{
  /** 请求父页面发一次测试告警。 */
  test: []
  /** 登录态变化：父页面需要刷新 /api/info。 */
  changed: []
}>()

const store = useAppStore()
const { obj, section, str, num, flag, draft, setDraft, setField } = useConfigForm()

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
    emit('changed')
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    alertSaving.value = false
  }
}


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
    emit('changed')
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
    emit('changed')
  } catch (e) {
    ui.err(describeError(e))
  }
}


watch(
  () => props.sec,
  (v) => {
    if (v === 'alert') syncAlertForm(true)
  },
)
onMounted(() => {
  syncAlertForm()
})
</script>

<template>
  <!-- 告警渠道配置 -->
  <div v-show="sec === 'alert'" data-sec="alert" class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-orange-600 text-white">ALERT</span>
      <span class="text-sm font-semibold text-slate-700">告警渠道</span>
      <span class="text-[11px] text-slate-400">{{ alertSub }}</span>
      <button
        class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
        :disabled="alertBusy || !canTest"
        @click="emit('test')"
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
      <span class="text-xs text-slate-500">{{ authEnabled ? '已启用' : '未启用 · 设置密码即启用' }}</span>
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
        {{ authEnabled ? '登录' : '设置密码并登录' }}
      </button>
      <button
        v-if="authEnabled"
        type="button"
        class="px-4 py-2 rounded-lg border border-slate-300 text-sm text-slate-600 hover:bg-slate-50"
        @click="logout"
      >
        登出
      </button>
    </div>
  </div></template>
