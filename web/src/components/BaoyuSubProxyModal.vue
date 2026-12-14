<!-- 聚合平台子平台代理二级弹窗。
     三态：跟随默认（继承平台「走网络代理」）/ 走代理 / 直连。
     唯一真相是 config.yml 的 sub_proxies：显式项优先，未配置跟随平台开关，
     后端不内置任何子平台缺省（473 需要「走代理」由本弹窗显式配置）。 -->
<script setup lang="ts">
import type { BaoyuSubPlatform } from '../api/types'
import SelDropdown from './SelDropdown.vue'

const props = defineProps<{
  platformLabel: string
  subs: BaoyuSubPlatform[]
  modelValue?: Record<string, boolean>
}>()

const emit = defineEmits<{
  close: []
  'update:modelValue': [value: Record<string, boolean>]
}>()

const options = [
  { value: 'default', label: '跟随默认' },
  { value: 'on', label: '走代理' },
  { value: 'off', label: '直连' },
]

function mode(id: number): string {
  const m = props.modelValue?.[String(id)]
  return m === true ? 'on' : m === false ? 'off' : 'default'
}

/** `default` 表示删掉覆盖项，继承平台开关。 */
function set(id: number, v: string): void {
  const next = { ...(props.modelValue ?? {}) }
  if (v === 'default') delete next[String(id)]
  else next[String(id)] = v === 'on'
  emit('update:modelValue', next)
}
</script>

<template>
  <Teleport to="body">
    <!-- 弹层由父级 v-if 控制挂载，Transition 只负责入场淡入（无内部 toggle 是预期写法）。 -->
    <transition name="fade">
      <!-- eslint-disable-next-line vue/require-toggle-inside-transition -->
      <div
        class="fixed inset-0 z-[95] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4"
        @click.self="emit('close')"
      >
        <div
          class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-lg max-h-[85vh] flex flex-col overflow-hidden"
          role="dialog"
          aria-modal="true"
        >
          <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
            <span class="w-2 h-2 rounded-full bg-violet-500"></span>
            <span class="text-base font-semibold text-slate-800">{{ platformLabel }} · 子平台代理</span>
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-slate-100 text-slate-500">
              缺省跟随平台开关
            </span>
            <button
              type="button"
              class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
              @click="emit('close')"
            >
              ×
            </button>
          </div>

          <div class="px-5 py-4 overflow-auto flex-1 min-h-0">
            <div v-if="!subs.length" class="py-6 text-center text-xs text-slate-400">
              登录鲍鱼会员后可选择子平台
            </div>
            <div
              v-for="s in subs"
              :key="s.id"
              class="flex items-center justify-between gap-3 py-2.5 border-b border-slate-100 last:border-0"
            >
              <span class="text-sm text-slate-700 truncate">
                {{ s.name }}
                <span class="text-[11px] text-slate-400">{{ s.id }}</span>
              </span>
              <SelDropdown
                :model-value="mode(s.id)"
                :options="options"
                @update:model-value="(v: string) => set(s.id, v)"
              />
            </div>
          </div>

          <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex justify-end shrink-0">
            <button
              type="button"
              class="px-4 py-2 rounded-lg bg-slate-800 text-white text-sm hover:bg-slate-900 transition-colors"
              @click="emit('close')"
            >
              完成
            </button>
          </div>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
