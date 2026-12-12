<!-- 取流拓扑：**一张**纵向运行架构图。
     外站 → 解密/签名 → L1 适配 → L2 取流 → Agora/WebRTC 分支 → L3a 暂存 →
     L3b 归档 → L4 后处理 → L5 控制面，两侧短线挂旁路信息，底部 INFRA 横切带。
     取数与链路组装在 `topology/useTopologyChain.ts`，节点卡在 `topology/GraphNode.vue`，
     详情弹层在 `topology/NodeDetailModal.vue`；本文件只做排版与交互接线。 -->
<script setup lang="ts">
import { ref } from 'vue'
import SelDropdown from './SelDropdown.vue'
import GraphNode from './topology/GraphNode.vue'
import NodeDetailModal from './topology/NodeDetailModal.vue'
import { useTopologyChain } from './topology/useTopologyChain'
import type { BaoyuChild, CrackStep, DecryptGroup, GraphNode as GraphNodeData } from './topology/types'
import type { Platform } from '../api/types'
import { useAppStore } from '../stores/app'
import { useConfigForm } from '../views/settings/useConfigForm'

const props = defineProps<{
  decryptGroups: DecryptGroup[]
  crackSteps: (p: Platform) => CrackStep[]
  baoyuChildren: BaoyuChild[]
  webrtcSteps: CrackStep[]
  audioModes: Array<{ value: string; label: string }>
  signTesting: boolean
  signTestResult: string
}>()
const emit = defineEmits<{ sign: [] }>()

const store = useAppStore()
const { str, setField } = useConfigForm()
const { sys, rooms, live, recording, mem, chain, infra, decryptCount } = useTopologyChain(props)

/** 弹层：当前查看的节点；INFRA 胶囊复用同一套。 */
const selected = ref<GraphNodeData | null>(null)
function openInfra(it: { name: string; note: string; state: string }): void {
  selected.value = {
    id: `infra-${it.name}`,
    name: `INFRA · ${it.name}`,
    desc: it.note,
    metric: it.state,
    unit: '',
    tint: 'slate',
    details: [
      { k: '模块', v: it.name },
      { k: '职责', v: it.note },
      { k: '当前状态', v: it.state },
      { k: '定位', v: '横切设施：被各层共享，不参与业务编排' },
    ],
  }
}
</script>

<template>
  <div class="card border overflow-hidden rounded-2xl">
    <!-- 图头 -->
    <div class="px-4 py-2.5 flex items-center gap-2 flex-wrap bg-gradient-to-r from-slate-50 via-white to-white border-b border-slate-100">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-700 text-white">ARCH</span>
      <span class="text-sm font-semibold text-slate-700">运行架构</span>
      <span class="text-[10.5px] text-slate-400 hidden md:inline">外站 → 归档 → 对外</span>
      <span class="flex items-center gap-2 ml-1 text-[9.5px] text-slate-400">
        <span class="inline-flex items-center gap-1"><span class="w-3.5 h-px bg-slate-300"></span>主链</span>
        <span class="inline-flex items-center gap-1"><span class="w-3.5 h-px border-t border-dashed border-violet-300"></span>分支</span>
        <span class="inline-flex items-center gap-1"><span class="w-1 h-1 rounded-full bg-blue-400"></span>点节点看参数</span>
      </span>
      <span class="ml-auto text-[10.5px] text-slate-500 tabular-nums">
        房间 {{ sys?.rooms_total ?? rooms.length }} · 在线 {{ live.length }} · 录制 {{ recording.length }} · 失败
        {{ sys?.rooms_failed ?? 0 }} · 内存 {{ mem }}
      </span>
      <span
        class="inline-flex items-center gap-1.5 text-[10.5px] font-medium px-2 py-0.5 rounded-full"
        :class="store.connected ? 'text-emerald-600 bg-emerald-50' : 'text-red-600 bg-red-50'"
      >
        <span class="w-1.5 h-1.5 rounded-full" :class="store.connected ? 'bg-emerald-500' : 'bg-red-500'"></span>
        {{ store.connected ? '实时' : '断连' }}
      </span>
    </div>

    <!-- 一张画布：纵向主链 + 两侧旁路 + 底部横切带 -->
    <div class="overflow-x-auto">
      <div class="min-w-[940px] px-4 py-3">
        <template v-for="n in chain" :key="n.id">
          <div class="grid grid-cols-[1fr_540px_1fr] items-center gap-2 mb-3">
            <!-- 左侧旁路 -->
            <div class="flex items-center justify-end gap-1.5 min-w-0">
              <div
                v-if="n.left"
                class="rounded-lg border border-dashed border-slate-200 bg-white/80 px-2 py-1 text-right min-w-0"
              >
                <div class="text-[9px] uppercase tracking-wide text-slate-400">{{ n.left.title }}</div>
                <div class="text-[10px] text-slate-600 truncate" :title="n.left.items.join(' · ')">
                  {{ n.left.items.join(' · ') }}
                </div>
              </div>
              <span v-if="n.left" class="h-px w-4 bg-slate-300 shrink-0"></span>
            </div>

            <!-- 主节点 -->
            <GraphNode :node="n" @open="selected = n">
              <!-- 解密节点：图面只留分类汇总，逐平台步骤放到弹层 -->
              <div
                v-if="n.kind === 'decrypt'"
                class="px-3.5 py-1.5 flex items-center gap-3 flex-wrap text-[10px] text-slate-500"
              >
                <span v-for="grp in props.decryptGroups" :key="grp.key" class="inline-flex items-center gap-1">
                  <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="grp.dot"></span>
                  <span class="font-medium text-slate-600">{{ grp.title }}</span>
                  <span class="text-slate-400">{{ grp.items.length }}</span>
                </span>
                <span class="ml-auto text-blue-500">点击查看 {{ decryptCount }} 个平台步骤 ›</span>
              </div>

              <!-- Agora 分支：收流步骤 + 音频 + 签名 -->
              <template v-if="n.kind === 'agora'">
                <div class="px-3.5 py-1 flex items-center gap-1 overflow-x-auto whitespace-nowrap">
                  <template v-for="(s, k) in props.webrtcSteps" :key="k">
                    <span class="text-[10px] text-slate-600">{{ s.t }}</span>
                    <span v-if="k < props.webrtcSteps.length - 1" class="text-slate-300 text-[9px]">›</span>
                  </template>
                </div>
                <div class="px-3.5 py-1.5 flex items-center gap-2 flex-wrap border-t border-slate-100" @click.stop>
                  <span class="text-[10px] text-slate-500 shrink-0">音频</span>
                  <SelDropdown
                    size="xs"
                    class="w-[126px]"
                    :model-value="str('agora', 'audio_mode') || 'copy'"
                    :options="props.audioModes"
                    @update:model-value="(v: string) => setField('agora.audio_mode', v)"
                  />
                  <button
                    type="button"
                    class="ml-auto px-2 py-0.5 rounded-md text-[10px] font-medium border border-slate-300 bg-white text-slate-700 transition-colors hover:border-violet-400 hover:text-violet-600 disabled:opacity-50 disabled:cursor-not-allowed"
                    :disabled="props.signTesting"
                    @click="emit('sign')"
                  >
                    {{ props.signTesting ? '签发中…' : '半糖签名测试' }}
                  </button>
                </div>
                <div
                  v-if="props.signTestResult"
                  class="px-3.5 pb-1.5 text-[10px] font-mono leading-snug text-slate-500 break-all"
                  @click.stop
                >
                  {{ props.signTestResult }}
                </div>
              </template>
            </GraphNode>

            <!-- 右侧旁路 -->
            <div class="flex items-center gap-1.5 min-w-0">
              <span v-if="n.right" class="h-px w-4 bg-slate-300 shrink-0"></span>
              <div
                v-if="n.right"
                class="rounded-lg border border-dashed border-slate-200 bg-white/80 px-2 py-1 min-w-0"
              >
                <div class="text-[9px] uppercase tracking-wide text-slate-400">{{ n.right.title }}</div>
                <div class="text-[10px] text-slate-600 truncate" :title="n.right.items.join(' · ')">
                  {{ n.right.items.join(' · ') }}
                </div>
              </div>
            </div>
          </div>
        </template>

        <!-- 底部横切带 -->
        <div class="mt-2 rounded-xl border border-slate-200 bg-gradient-to-r from-slate-50 via-slate-50/70 to-white px-3 py-1.5 flex items-center gap-3 flex-wrap">
          <span class="text-[9px] font-bold px-1.5 py-[1px] rounded bg-slate-600 text-white">INFRA</span>
          <span class="text-[10px] text-slate-400">被各层共享，不参与编排</span>
          <button
            v-for="it in infra"
            :key="it.name"
            type="button"
            class="inline-flex items-center gap-1 text-[10.5px] text-slate-600 rounded-md px-1.5 py-0.5 transition-colors hover:bg-white hover:shadow-sm"
            @click="openInfra(it)"
          >
            <span class="w-1.5 h-1.5 rounded-full" :class="it.ok ? 'bg-emerald-500' : 'bg-amber-500'"></span>
            <span class="font-medium">{{ it.name }}</span>
            <span class="text-slate-400">{{ it.state }}</span>
          </button>
        </div>
      </div>
    </div>

    <NodeDetailModal
      :node="selected"
      :decrypt-groups="props.decryptGroups"
      :crack-steps="props.crackSteps"
      :baoyu-children="props.baoyuChildren"
      @close="selected = null"
    />
  </div>
</template>
