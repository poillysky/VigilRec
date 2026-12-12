<!-- 一个链路节点：卡片 + 底部箭头（指向下一层）。默认插槽放该节点特有的内容
     （解密汇总 / Agora 控件），通用部分（层徽标、指标行、水位条）在组件内。 -->
<script setup lang="ts">
import { HEADS, TINTS, barTone, type GraphNode } from './types'

defineProps<{ node: GraphNode }>()
const emit = defineEmits<{ open: [] }>()
</script>

<template>
  <div
    class="group relative cursor-pointer"
    role="button"
    tabindex="0"
    :aria-label="`查看 ${node.name} 详细参数`"
    @click="emit('open')"
    @keydown.enter.prevent="emit('open')"
    @keydown.space.prevent="emit('open')"
  >
    <div
      class="rounded-xl border bg-white transition-all duration-150 overflow-hidden"
      :class="
        node.dashed
          ? 'border-dashed border-violet-300 hover:border-violet-400 hover:shadow-md hover:shadow-violet-100'
          : 'border-slate-200 hover:border-blue-300 hover:shadow-md hover:shadow-blue-100/60'
      "
    >
      <div
        class="pl-3.5 pr-3 py-2 flex items-center gap-2 border-b border-slate-100 bg-gradient-to-r to-white"
        :class="HEADS[node.tint || 'slate']"
      >
        <span v-if="node.l" class="text-[9px] font-bold px-1.5 py-[1px] rounded shrink-0" :class="TINTS[node.tint || 'slate']">
          {{ node.l }}
        </span>
        <span class="text-[12px] font-semibold text-slate-800 shrink-0">{{ node.name }}</span>
        <span v-if="node.desc" class="text-[10px] text-slate-400 truncate">{{ node.desc }}</span>
        <span class="ml-auto text-[13px] font-semibold tabular-nums text-slate-800 shrink-0">
          {{ node.metric }}<span class="ml-1 text-[10px] font-normal text-slate-400">{{ node.unit }}</span>
        </span>
        <span class="text-[9.5px] text-blue-500 opacity-0 group-hover:opacity-100 transition-opacity shrink-0">详情 ›</span>
      </div>

      <div v-if="node.rows" class="px-3.5 py-1 flex flex-wrap items-baseline gap-x-3 gap-y-0.5 text-[10.5px] text-slate-600">
        <span v-for="r in node.rows" :key="r.k" class="inline-flex items-baseline gap-1 min-w-0">
          <span class="text-slate-400 shrink-0">{{ r.k }}</span>
          <span class="font-medium truncate max-w-[190px]" :title="r.v">{{ r.v }}</span>
        </span>
      </div>

      <div v-if="node.bar != null" class="px-3.5 pb-1.5">
        <div class="h-1 rounded-full bg-slate-100 overflow-hidden">
          <div
            class="h-full rounded-full transition-all duration-500"
            :class="barTone(node.bar)"
            :style="{ width: `${Math.min(Math.max(node.bar, 0), 100)}%` }"
          ></div>
        </div>
      </div>

      <slot />
    </div>

    <!-- 底部箭头：卡片收成尖角，指向下一层 -->
    <span
      class="absolute left-1/2 -translate-x-1/2 -bottom-[6px] w-3.5 h-3.5 rotate-45 bg-white border-r border-b"
      :class="node.dashed ? 'border-violet-300' : 'border-slate-200'"
    ></span>
  </div>
</template>
