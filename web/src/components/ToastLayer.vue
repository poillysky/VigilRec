<!-- 全局轻提示层，配合 `ui.toast()` 使用（禁止原生 alert）。 -->
<script setup lang="ts">
import { ui, uiState } from '../stores/ui'

const state = uiState

function kindClass(kind: string): string {
  if (kind === 'error' || kind === 'err') return 'bg-red-600'
  if (kind === 'success' || kind === 'ok') return 'bg-green-600'
  if (kind === 'warn') return 'bg-amber-600'
  return 'bg-slate-800'
}
</script>

<template>
  <div class="fixed top-5 right-5 z-[100] flex flex-col gap-2 items-end">
    <transition-group name="toast">
      <button
        v-for="t in state.toasts"
        :key="t.id"
        type="button"
        class="min-w-[200px] max-w-[380px] px-4 py-3 rounded-lg shadow-lg text-sm text-white text-left"
        :class="kindClass(t.kind)"
        @click="ui.dismissToast(t.id)"
      >
        {{ t.message }}
      </button>
    </transition-group>
  </div>
</template>

<style scoped>
.toast-enter-from,
.toast-leave-to {
  opacity: 0;
  transform: translateX(20px);
}
.toast-enter-active,
.toast-leave-active {
  transition: all 0.3s ease;
}
</style>
