// 代理四腿运行态（E-01）：状态读取 + 现场探测。概览与网络分区共用。
import { computed, ref } from 'vue'
import { api } from '../../api/client'
import { describeError, ui } from '../../stores/ui'
import type { ProxyProbeReply, ProxyStatus } from '../../api/types'

function createProxyStatus() {
// ---------------------------------------------------------------- 代理三腿
//
// 四条腿（api / cdn / browse / upload）走不同出口：cdn 是录制数据面，挂了
// 表现是「所有房间同时断流」，但房间列表上看不出原因；upload 只管封面与
// 成品上传。概览页要能一眼看到哪条腿在降级，并能当场点一次真实探测。
const proxy = ref<ProxyStatus | null>(null)
const proxyBusy = ref('')
const proxyTested = ref<Record<string, ProxyProbeReply>>({})
const LEG_LABELS: Record<string, string> = {
  api: '接口',
  cdn: '数据面',
  browse: '浏览',
  upload: '上传',
}
async function loadProxy(): Promise<void> {
  try {
    proxy.value = await api.proxyStatus()
  } catch {
    proxy.value = null
  }
}
function legLabel(leg: string): string {
  return LEG_LABELS[leg] ?? leg
}
/** 探测失败原因的中文名（后端给的是 `dns`/`timeout` 这类码）。 */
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
async function testLeg(leg: string): Promise<void> {
  proxyBusy.value = leg
  try {
    const r = await api.proxyTest(leg)
    proxyTested.value = { ...proxyTested.value, [leg]: r }
    if (r.ok) {
      const loc = r.exit_loc ? ` · 出口 ${r.exit_loc}` : ''
      ui.ok(`${legLabel(leg)} 通 · ${r.latency_ms}ms${loc}`)
    } else {
      ui.err(`${legLabel(leg)} 不通：${r.hint || r.failure}`)
    }
    await loadProxy()
  } catch (e) {
    ui.err(describeError(e))
  } finally {
    proxyBusy.value = ''
  }
}
const proxyBad = computed(() => (proxy.value?.degraded_total ?? 0) > 0)
const proxyCls = computed(() => (proxyBad.value ? 'text-amber-600' : 'text-green-600'))
const FALLBACK_LABELS: Record<string, string> = { direct: '直连兜底', fail: '直接报错' }
const proxySub = computed(() => {
  const p = proxy.value
  if (!p) return '读取中…'
  const direct = p.legs.filter((l) => l.direct).length
  const deg = p.degraded_total ? ` · 降级 ${p.degraded_total}` : ''
  const bk = p.backups ? ` · 备份 ${p.backups}` : ''
  const fb = FALLBACK_LABELS[p.fallback] ?? p.fallback
  return `${p.legs.length} 条腿 · ${direct} 直连${bk}${deg} · ${fb}`
})


  return {
    proxy, proxyBusy, proxyTested, loadProxy, legLabel, failureLabel,
    testLeg, proxyBad, proxyCls, proxySub,
  }
}

type ProxyStatusData = ReturnType<typeof createProxyStatus>
let data: ProxyStatusData | null = null

export function useProxyStatus(): ProxyStatusData {
  data ??= createProxyStatus()
  return data
}
