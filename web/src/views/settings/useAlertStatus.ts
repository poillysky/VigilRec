// 告警运行态（E-01）：渠道数/发送统计 + 测试发送。概览与系统分区共用。
import { computed, ref } from 'vue'
import { api } from '../../api/client'
import { useAppStore } from '../../stores/app'
import { describeError, ui } from '../../stores/ui'
import type { AlertStatus, AlertTestResult } from '../../api/types'

function createAlertStatus() {
  const store = useAppStore()
const alert = ref<AlertStatus | null>(null)
const alertBusy = ref(false)
async function loadAlert(): Promise<void> {
  try {
    alert.value = await api.alertStatus()
  } catch {
    alert.value = null
  }
}
const alertConfigured = computed(() => !!store.sys?.alert_enabled)
const alertCls = computed(() => (alertConfigured.value ? 'text-green-600' : 'text-red-600'))
const alertSub = computed(() => {
  const a = alert.value
  if (!a) return '读取中…'
  if (!a.channels) return '未配置渠道 · 无外部告警'
  const fail = a.failed ? ` · 失败 ${a.failed}` : ''
  return `${a.channels} 个渠道 · 已发 ${a.sent}${fail}`
})
/** 测试结果按 `label` 索引，模板里逐渠道显示对勾/叉。 */
const alertTested = ref<Record<string, AlertTestResult>>({})
async function testAlert(): Promise<void> {
  alertBusy.value = true
  alertTested.value = {}
  try {
    const r = await api.alertTest()
    const map: Record<string, AlertTestResult> = {}
    for (const it of r.results) map[it.label] = it
    alertTested.value = map
    if (!r.channels) {
      ui.warn(r.hint ?? '尚未配置任何告警渠道')
    } else if (r.ok) {
      ui.ok(`${r.channels} 个渠道全部收到测试消息`)
    } else {
      const bad = r.results.filter((x) => !x.ok).length
      ui.err(`${bad}/${r.channels} 个渠道测试失败`)
    }
    await loadAlert()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    alertBusy.value = false
  }
}


  return {
    alert, alertBusy, loadAlert, alertConfigured, alertCls, alertSub,
    alertTested, testAlert,
  }
}

type AlertStatusData = ReturnType<typeof createAlertStatus>
let data: AlertStatusData | null = null

export function useAlertStatus(): AlertStatusData {
  data ??= createAlertStatus()
  return data
}
