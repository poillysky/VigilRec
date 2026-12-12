<!-- 列表工具栏（E-02）：平台筛选 + 计数 + 轮询提示 + 刷新。
     纯展示/受控组件：筛选值用 v-model，刷新只发事件，不碰页面状态。 -->
<script setup lang="ts">
import SelDropdown from './SelDropdown.vue'

defineProps<{
  modelValue: string
  options: Array<{ value: string; label: string }>
  count: number
  pollInterval: string | number
  maxConcurrent: string | number
  refreshing: boolean
}>()
const emit = defineEmits<{
  'update:modelValue': [value: string]
  refresh: []
}>()
</script>

<template>
  <div class="flex items-center gap-3 px-4 py-3 border-b border-slate-100 flex-wrap">
    <SelDropdown
      :model-value="modelValue"
      :options="options"
      class="w-40 shrink-0"
      @update:model-value="(v) => emit('update:modelValue', v)"
    />
    <span class="text-sm text-slate-500">共 <b class="text-slate-800">{{ count }}</b> 个房间</span>
    <div class="ml-auto flex items-center gap-3">
      <span class="text-xs text-slate-400">每 {{ pollInterval }}s 轮询 · 并发上限 {{ maxConcurrent }}</span>
      <button
        type="button"
        class="inline-flex items-center gap-1.5 rounded-lg bg-blue-600 px-3.5 py-1.5 text-xs font-medium text-white shadow-sm transition-all duration-150 hover:bg-blue-700 active:scale-[.97] focus:outline-none focus-visible:ring-2 focus-visible:ring-blue-300 disabled:cursor-not-allowed disabled:opacity-50"
        :disabled="refreshing"
        @click="emit('refresh')"
      >
        <span v-if="refreshing" class="inline-block animate-spin">⟳</span>
        {{ refreshing ? '探测中' : '刷新状态' }}
      </button>
    </div>
  </div>
</template>
