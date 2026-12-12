<!-- 平台连通性二级弹窗。
     验的是「这台机器连不连得上这个平台」：域名清单与走哪条腿由后端
     `vigilrec_sources::health` 给出，前端只负责发请求与翻译失败码。 -->
<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api } from '../api/client'
import { describeError } from '../stores/ui'
import type { PlatformHealth } from '../api/types'

const props = defineProps<{
  platform: string
  platformLabel: string
}>()

const emit = defineEmits<{ close: [] }>()

const health = ref<PlatformHealth | null>(null)
const healthBusy = ref(false)
const healthError = ref('')

async function runHealth(): Promise<void> {
  healthBusy.value = true
  healthError.value = ''
  health.value = null
  try {
    health.value = await api.platformHealth(props.platform)
  } catch (e) {
    healthError.value = describeError(e)
  } finally {
    healthBusy.value = false
  }
}

/** 总结卡标题：无域名 / 全通 / 有断。 */
const healthTitle = computed<string>(() => {
  const h = health.value
  if (!h) return ''
  if (h.total === 0) return '无固定入口域名'
  return h.ok ? '入口域名全部可达' : '存在不可达域名'
})

/**
 * 失败分类的中文名。
 *
 * 后端已给 `hint`（处置建议），这里只翻失败码本身——把 `connect_refused`
 * 原样显示给用户等于没翻译。
 */
const FAILURE_LABELS: Record<string, string> = {
  none: '',
  invalid_url: '地址非法',
  auth_required: '代理认证失败',
  connect_refused: '连接被拒',
  timeout: '超时',
  dns: 'DNS 解析失败',
  tls: 'TLS 握手失败',
  transport: '传输层错误',
}

function failureLabel(code: string): string {
  return FAILURE_LABELS[code] ?? code
}

/** 状态点颜色：通绿、断红、无域名灰。 */
function dotCls(ok: boolean): string {
  return ok ? 'bg-emerald-500' : 'bg-red-500 animate-pulse'
}

// 弹窗打开即探测：用户点「平台连通性」就是为了看结果，不再多一步点按钮。
onMounted(() => {
  void runHealth()
})
</script>

<template>
  <Teleport to="body">
    <!-- 弹层由父级 v-if 控制挂载，Transition 只负责入场淡入。 -->
    <transition name="fade">
      <!-- eslint-disable-next-line vue/require-toggle-inside-transition -->
      <div
        class="fixed inset-0 z-[90] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4"
        @click.self="emit('close')"
      >
        <div
          class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-xl max-h-[85vh] flex flex-col overflow-hidden"
          role="dialog"
          aria-modal="true"
        >
          <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
            <span class="w-2 h-2 rounded-full bg-teal-500"></span>
            <span class="text-base font-semibold text-slate-800">{{ platformLabel }} · 平台连通性</span>
            <button
              type="button"
              class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
              @click="emit('close')"
            >
              ×
            </button>
          </div>

          <div class="px-5 py-4 overflow-auto flex flex-col gap-2">
            <p v-if="healthError" class="text-[11px] text-red-600 leading-relaxed break-all">
              {{ healthError }}
            </p>

            <template v-else-if="health">
              <!-- 总结卡：一眼看结论，细节在下面的逐域名列表 -->
              <div
                class="rounded-xl border px-3.5 py-3 flex items-center gap-3"
                :class="
                  health.ok
                    ? 'border-emerald-200/70 bg-emerald-50/40'
                    : 'border-red-200/70 bg-red-50/40'
                "
              >
                <span
                  class="w-8 h-8 rounded-full grid place-items-center text-sm font-bold shrink-0 ring-1"
                  :class="
                    health.ok
                      ? 'bg-emerald-100 text-emerald-600 ring-emerald-200/70'
                      : 'bg-red-100 text-red-600 ring-red-200/70'
                  "
                >
                  {{ health.ok ? '✓' : '!' }}
                </span>
                <div class="min-w-0 flex-1">
                  <div class="flex items-center gap-2 flex-wrap">
                    <span
                      class="text-sm font-semibold"
                      :class="health.ok ? 'text-emerald-700' : 'text-red-700'"
                    >
                      {{ healthTitle }}
                    </span>
                    <span
                      v-if="!health.use_proxy"
                      class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-700 ring-1 ring-amber-200/60"
                    >
                      强制直连
                    </span>
                  </div>
                  <p class="mt-1 text-[11px] text-slate-500">
                    <template v-if="health.total > 0">
                      共 {{ health.total }} 个域名 ·
                      <span class="text-emerald-600 font-medium">通 {{ health.passed }}</span>
                      ·
                      <span :class="health.total > health.passed ? 'text-red-600 font-medium' : ''">
                        断 {{ health.total - health.passed }}
                      </span>
                    </template>
                    <template v-else>该平台没有可探测的固定入口域名</template>
                  </p>
                </div>
              </div>

              <p v-if="health.hint" class="text-[11px] text-slate-500 leading-relaxed">
                {{ health.hint }}
              </p>

              <div v-for="t in health.targets" :key="t.url" class="flex flex-col gap-0.5 py-1">
                <div class="flex items-center gap-2 text-[11px]">
                  <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="dotCls(t.ok)"></span>
                  <span class="font-medium text-slate-700 shrink-0">{{ t.label }}</span>
                  <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-500 shrink-0">
                    {{ t.leg }}{{ t.direct ? ' · 直连' : '' }}
                  </span>
                  <span class="font-mono text-slate-400 truncate">{{ t.url }}</span>
                  <span class="ml-auto font-mono text-slate-500 shrink-0">
                    {{ t.ok ? t.latency_ms + 'ms' : failureLabel(t.failure) }}
                  </span>
                </div>
                <p
                  v-if="!t.ok && t.hint"
                  class="text-[10px] text-red-600/90 pl-3.5 leading-relaxed break-all"
                >
                  {{ t.hint }}
                </p>
              </div>
            </template>

            <p v-else class="text-[11px] text-slate-400 leading-relaxed py-2">
              {{ healthBusy ? '正在探测平台入口域名…' : '暂无探测结果' }}
            </p>
          </div>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
