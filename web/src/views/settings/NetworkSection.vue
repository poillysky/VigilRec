<!-- 网络与代理（E-01）：出口代理 / 浏览器指纹 / 兜底策略 + 详细配置弹窗。
     草稿与保存统一走 useConfigForm()，组件自身不持有配置状态。 -->
<script setup lang="ts">
import { ref } from 'vue'
import FieldRow from '../../components/FieldRow.vue'
import SelDropdown from '../../components/SelDropdown.vue'
import ProxyConfigModal from '../../components/ProxyConfigModal.vue'
import { useAppStore } from '../../stores/app'
import { useConfigForm } from './useConfigForm'

const store = useAppStore()
const { section, str, draft, setDraft, setField } = useConfigForm()

const browserProfiles = [
  { value: 'chrome', label: 'Chrome' },
  { value: 'safari', label: 'Safari' },
  { value: 'firefox', label: 'Firefox' },
]
/** 兜底策略选项（`direct` = 代理全灭直连，`fail` = 报错）。 */
const fallbackModes = [
  { value: 'direct', label: '直连兜底' },
  { value: 'fail', label: '直接报错' },
]
const proxyLegs = ['api', 'cdn', 'browse', 'upload'] as const

function proxyOf(key: string): string {
  const p = section('net').proxies
  const o = p && typeof p === 'object' ? (p as Record<string, unknown>) : {}
  const v = o[key]
  return typeof v === 'string' ? v : ''
}

/** 共用出口的草稿值（取 api 腿当前值作为代表）。 */
function sharedProxy(): string {
  return proxyOf('api')
}

/**
 * 一次写四条腿。
 *
 * 逐条 `await` 而不是 `Promise.all`：`store.updateField` 用单一
 * `configVersion` 乐观锁，并发请求会拿到同一个版本号，后几个必然 409。
 */
async function setSharedProxy(v: string): Promise<void> {
  for (const leg of proxyLegs) {
    await store.updateField(`net.proxies.${leg}`, v)
  }
}

const proxyOpen = ref(false)
</script>

<template>
  <!-- 网络与代理 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">NET</span>
      <span class="text-sm font-semibold text-slate-700">网络与代理</span>
    </div>
    <div class="px-5 py-2">
      <FieldRow label="浏览器指纹">
        <SelDropdown
          :model-value="str('net', 'browser_profile') || 'chrome'"
          :options="browserProfiles"
          @update:model-value="(v) => setField('net.browser_profile', v)"
        />
      </FieldRow>
      <FieldRow label="出口代理">
        <input
          class="cfgtext"
          placeholder="http://127.0.0.1:7890（留空 = 直连）"
          :value="draft('net.proxies.api', sharedProxy())"
          @input="setDraft('net.proxies.api', ($event.target as HTMLInputElement).value)"
          @blur="setSharedProxy(draft('net.proxies.api', sharedProxy()))"
          @keyup.enter="setSharedProxy(draft('net.proxies.api', sharedProxy()))"
        />
      </FieldRow>
      <FieldRow label="代理全灭时">
        <SelDropdown
          :model-value="str('net', 'proxy_fallback') || 'direct'"
          :options="fallbackModes"
          @update:model-value="(v) => setField('net.proxy_fallback', v)"
        />
      </FieldRow>
      <!-- 分腿 / 认证 / 备份 / ECH / 限流收进弹窗：这些偶尔才动一次，
           内联展开会把分区撑到两屏，而日常只改上面那个出口地址。 -->
      <div class="flex items-center justify-end py-2.5">
        <button
          type="button"
          class="px-3 py-1.5 rounded-lg border border-slate-200 text-[12px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600"
          @click="proxyOpen = true"
        >
          详细配置
        </button>
      </div>
    </div>
  </div>

  <ProxyConfigModal v-if="proxyOpen" @close="proxyOpen = false" />
</template>
