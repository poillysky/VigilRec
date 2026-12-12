<!-- 节点详情弹层：自绘遮罩 + 卡片，Esc / 遮罩 / 关闭按钮都能关。
     正文是「键 → 值」参数；`decrypt` 节点额外展开逐平台分步链路。 -->
<script setup lang="ts">
import { onBeforeUnmount, onMounted } from 'vue'
import { HEADS, TINTS, formBadge, type BaoyuChild, type CrackStep, type DecryptGroup, type GraphNode } from './types'
import type { Platform } from '../../api/types'

const props = defineProps<{
  node: GraphNode | null
  decryptGroups: DecryptGroup[]
  crackSteps: (p: Platform) => CrackStep[]
  baoyuChildren: BaoyuChild[]
}>()
const emit = defineEmits<{ close: [] }>()

function onKey(e: KeyboardEvent): void {
  if (e.key === 'Escape' && props.node) emit('close')
}
onMounted(() => window.addEventListener('keydown', onKey))
onBeforeUnmount(() => window.removeEventListener('keydown', onKey))
</script>

<template>
  <Teleport to="body">
    <Transition name="fade">
      <div
        v-if="node"
        class="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/35 backdrop-blur-[2px] p-4"
        @click.self="emit('close')"
      >
        <div class="w-full max-w-2xl max-h-[82vh] rounded-2xl bg-white shadow-2xl flex flex-col overflow-hidden">
          <div
            class="px-5 py-3 flex items-center gap-2 border-b border-slate-100 bg-gradient-to-r to-white"
            :class="HEADS[node.tint || 'slate']"
          >
            <span v-if="node.l" class="text-[10px] font-bold px-1.5 py-0.5 rounded" :class="TINTS[node.tint || 'slate']">
              {{ node.l }}
            </span>
            <div class="min-w-0">
              <div class="text-sm font-semibold text-slate-800 truncate">{{ node.name }}</div>
              <div v-if="node.desc" class="text-[11px] text-slate-400 truncate">{{ node.desc }}</div>
            </div>
            <span v-if="node.metric" class="ml-auto text-sm font-semibold tabular-nums text-slate-700 shrink-0">
              {{ node.metric }}<span class="ml-1 text-[10px] font-normal text-slate-400">{{ node.unit }}</span>
            </span>
            <button
              type="button"
              class="ml-1 w-7 h-7 rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors flex items-center justify-center shrink-0"
              aria-label="关闭"
              @click="emit('close')"
            >
              ✕
            </button>
          </div>

          <div class="overflow-auto px-5 py-3">
            <div class="grid grid-cols-1 sm:grid-cols-2 gap-x-6 gap-y-1.5">
              <div
                v-for="d in node.details || []"
                :key="d.k"
                class="flex items-baseline gap-2 min-w-0 py-0.5 border-b border-dashed border-slate-100"
              >
                <span class="text-[10.5px] text-slate-400 shrink-0">{{ d.k }}</span>
                <span class="text-[11px] text-slate-700 font-medium ml-auto text-right break-all">{{ d.v }}</span>
              </div>
            </div>

            <!-- 解密节点：逐平台完整步骤 + 每步说明 -->
            <div v-if="node.kind === 'decrypt'" class="mt-3 flex flex-col gap-2.5">
              <template v-for="grp in decryptGroups" :key="grp.key">
                <div class="flex items-center gap-2">
                  <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="grp.dot"></span>
                  <span class="text-[11px] font-semibold text-slate-600">{{ grp.title }}</span>
                  <span class="text-[10px] text-slate-400">{{ grp.items.length }} 个平台</span>
                </div>
                <div
                  v-for="p in grp.items"
                  :key="p.id"
                  class="rounded-xl border border-slate-200/80 bg-slate-50/40 px-3 py-2"
                >
                  <div class="flex items-center gap-2 flex-wrap">
                    <span class="text-[11.5px] font-semibold text-slate-800">{{ p.name || p.id }}</span>
                    <span class="text-[9px] px-1 py-[1px] rounded-full font-medium" :class="formBadge(p).cls">
                      {{ formBadge(p).text }}
                    </span>
                    <span class="text-[10px] text-slate-400">{{ p.form_label || p.form || '未声明' }}</span>
                    <span class="ml-auto text-[10px] text-slate-400 truncate max-w-[240px]" :title="p.reuses">
                      {{ p.reuses || '—' }}
                    </span>
                  </div>
                  <ol class="mt-1.5 flex flex-col gap-1">
                    <li v-for="(s, k) in crackSteps(p)" :key="k" class="flex items-start gap-2">
                      <span
                        class="w-4 h-4 rounded-full text-[9px] font-bold text-white flex items-center justify-center shrink-0"
                        :class="grp.dot"
                      >
                        {{ k + 1 }}
                      </span>
                      <div class="min-w-0">
                        <div class="text-[10.5px] font-medium text-slate-700">{{ s.t }}</div>
                        <div v-if="s.d" class="text-[10px] text-slate-400 leading-4">{{ s.d }}</div>
                      </div>
                    </li>
                  </ol>
                  <div v-if="p.id === 'baoyu'" class="mt-2 flex flex-col gap-1.5">
                    <div class="text-[10px] text-slate-400">聚合平台，按 plat_id 分流：</div>
                    <div
                      v-for="c in baoyuChildren"
                      :key="c.code"
                      class="rounded-lg bg-white border border-slate-200/70 px-2.5 py-1.5"
                    >
                      <div class="flex items-center gap-2">
                        <span class="text-[10.5px] font-semibold text-slate-700">{{ c.name }}</span>
                        <span class="text-[9px] font-mono text-slate-400">{{ c.code }}</span>
                        <span class="text-[10px] text-slate-500">{{ c.route }}</span>
                      </div>
                      <div class="mt-1 text-[10px] text-slate-500">
                        {{ c.steps.map((s) => s.t).join(' › ') }}
                      </div>
                    </div>
                  </div>
                </div>
              </template>
            </div>
          </div>

          <div class="px-5 py-2 border-t border-slate-100 bg-slate-50/60 flex items-center gap-2">
            <span class="text-[10px] text-slate-400">数据来自 SSE 实时快照；配置项以 config.yml 为准</span>
            <button
              type="button"
              class="ml-auto px-3 py-1 rounded-lg text-[11px] font-medium bg-slate-800 text-white hover:bg-slate-700 transition-colors"
              @click="emit('close')"
            >
              关闭
            </button>
          </div>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.fade-enter-active,
.fade-leave-active {
  transition: opacity 0.15s ease;
}
.fade-enter-from,
.fade-leave-to {
  opacity: 0;
}
</style>
