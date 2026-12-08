<script setup lang="ts">
// 自绘复选框（支持半选），替代原生 input[type=checkbox]。
defineProps<{ checked?: boolean; indeterminate?: boolean }>()
const emit = defineEmits<{ change: [] }>()
function onClick() { emit('change') }
</script>

<template>
  <button type="button" @click.stop="onClick"
    class="w-4 h-4 rounded-[4px] border flex items-center justify-center text-[10px] leading-none transition-colors shrink-0"
    :class="(checked || indeterminate)
      ? 'bg-blue-600 border-blue-600 text-white'
      : 'bg-white border-slate-300 hover:border-slate-400'">
    <span v-if="indeterminate" class="w-2 h-0.5 bg-white rounded"></span>
    <span v-else-if="checked">✓</span>
  </button>
</template>
